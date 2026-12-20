# Testing and Verification (`ucc-rusted`)

[Building and Packaging](BUILDING.md) · [Migration and Recovery](MIGRATION_AND_RECOVERY.md)

This document covers the Rust workspace verification suite, `uwcc-rs` kernel `no_std` unit tests and C11/C++20 UAPI ABI checks, C++/Qt6 CTest suites (normal, standalone Rust runtime, and read-only preview), automated `ucc-gui` `ldd` linkage verification (`M12.7` / `ADR-01`), packaging and repository hygiene checks, GitHub Actions CI workflows, isolated test harnesses, and the hardware acceptance checklist.

---

## 1. Rust Workspace Verification

Run all commands from the repository root. Use an out-of-tree `CARGO_TARGET_DIR` to keep the working tree clean, and append `--offline` in offline environments.

> **Executable `TMPDIR` requirement on `noexec` `/tmp` hosts:** Several integration tests in `ucc-hardware` compile and load or execute temporary C/C++ fixtures and mock shared libraries (such as mock `libnvidia-ml.so.1` for NVML tests, `uwcc.h` UAPI probes, and `LD_PRELOAD` shims for `sysfs_path_containment`). If `/tmp` is mounted `noexec`, `dlopen()` or executing binaries from `/tmp` fails with `EACCES`. Point `TMPDIR` (and `CARGO_TARGET_DIR`) to a directory on an executable filesystem before running `cargo test` or CTest:
>
> ```bash
> export TMPDIR="${XDG_CACHE_HOME:-$HOME/.cache}/ucc-tmp"
> export CARGO_TARGET_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/ucc-cargo-target"
> mkdir -p "$TMPDIR" "$CARGO_TARGET_DIR"
> ```

### Full Lint, Formatting, Version Parity, and Test Gate

```bash
# 1. Version parity across all manifests and strict parser checks
cargo run -p xtask --locked -- check-versions
cargo run -p xtask --locked -- parser-check

# 2. Formatting check
cargo fmt --all -- --check

# 3. Static analysis with Clippy (all targets, warnings denied)
cargo clippy --workspace --all-targets --locked -- -D warnings

# 4. Full workspace unit and integration test suite on an isolated D-Bus session bus
dbus-run-session -- cargo test --workspace --locked --no-fail-fast
```

Targeted run for the core daemon, client, and tooling crates (add `-p ucc-contracts -p ucc-daemon-core -p ucc-hardware -p ucc-lighting` to cover all 12 workspace crates):

```bash
dbus-run-session -- cargo test --locked \
  -p uccd -p ucc-core -p ucc-config -p ucc-dbus \
  -p ucc-cli -p ucc-desktop -p ucc-session-agent -p xtask
```

In CI (`.github/workflows/build.yml`), workspace tests run on both the pinned toolchain (`1.99.1`) and MSRV (`1.89.0`) with `--locked --no-fail-fast`.

### Verified Test Suites (`v1.2.0-rc.2`)

| Suite | Command / Surface | Passed | Failed | Skipped |
| --- | --- | ---: | ---: | ---: |
| `workspace-release-tests` | `dbus-run-session -- cargo test --workspace --release --locked --no-fail-fast` (`CARGO_PROFILE_RELEASE_LTO=off`) | `2 281` | `0` | `2` |
| `sim-mode-a-tests` | `cargo test --manifest-path tools/Cargo.toml --profile sim-mode-a --workspace --locked --no-fail-fast` | `414` | `0` | `0` |
| `uwcc-kernel-no-std-tests` | `rustc --edition 2021 -D warnings --test kernel/uwcc-rs/src/{ring_buffer,validation}.rs` | `24` | `0` | `0` |
| `offline-tarball-smoke` | `cargo check --workspace --offline --locked` (12 workspace members) | `12` | `0` | `0` |

Additional verification suites executed for `v1.2.0-rc.2`: Qt6 `ucc-gui` RelWithDebInfo + Preview (`UCC_READ_ONLY_PREVIEW=ON`) `ldd`/CTest, `tools/driver-in-vm`, `STAND.TIER2` (`IT5571`), and TLA+ TLC model checking.

### Rust Workspace Inventory (12 Crates, 198 Integration Targets)

All 12 workspace members declared in `Cargo.toml` are exercised by `dbus-run-session -- cargo test --workspace --locked`:

| Crate | Integration Targets | Integration Suites (`crates/<crate>/tests/`) |
| --- | ---: | --- |
| `ucc-core` | 14 | `a1_rc007_core_regressions`, `core_charging_and_fans`, `core_display_and_thresholds`, `core_edge_cases`, `core_profile_invariants`, `core_remaining_coverage`, `core_serialization`, `core_validation_rules`, `cpu_and_cooling_properties`, `domain_validation`, `dto_mapping`, `power_policy_properties`, `property_invariants`, `release_v1_regressions` |
| `ucc-contracts` | 2 | `a1_rc007_action_regressions`, `contracts_action_coverage` |
| `ucc-daemon-core` | 29 | `a1_rc001_arbiter_regressions`, `a1_rc002_tx_journal_regressions`, `a1_rc006_lifecycle_regressions`, `agent1_audit_regressions`, `daemon_core_dispatch_controllers_coverage`, `daemon_core_full_coverage`, `daemon_core_wave3_coverage`, `daemon_core_wave4_coverage`, `executor_eventbus_and_controllers`, `ha_formal_model_check`, `ha_mcdc_and_faults`, `ha_perf_bench`, `ha_plus_crash_and_soak`, `ha_plus_model_checker`, `hardware_port_dispatch`, `loom_arbiter_fencing`, `p0_barrier_and_lifecycle`, `r1_arbiter_lifecycle_regressions`, `r1_executor_idempotency_regressions`, `r1_tx_journal_regressions`, `rca_systemic_gates`, `tx_fault_matrix_and_journal`, `w3_f1_regressions`, `w4_f1_regressions`, `w5_f2_regressions`, `w6_f2_regressions`, `wave2_telemetry_regressions`, `wave_c_round1_regressions`, `wave_d_issues` |
| `ucc-config` | 22 | `config_and_import_fuzz_corpus`, `config_atomic_writes`, `config_backup_and_defaults`, `config_coverage`, `config_edge_cases`, `config_file_permissions`, `config_hardening_regression`, `config_migration_v1_2`, `config_persistence`, `config_policy_parsing`, `config_remaining_coverage`, `config_schema_migration`, `config_security`, `config_thresholds_and_restore`, `config_validation`, `config_wave3_coverage`, `config_wave4_coverage`, `corruption_recovery`, `offline_import`, `platform_backend_settings`, `settings_manager_tests`, `windows_platform_paths` |
| `ucc-hardware` | 43 | `a1_rc008_hardware_regressions`, `agent1_hardware_regressions`, `cooler_protocol`, `cooler_stress_tests`, `cooling_engine`, `cpu_topology_and_control`, `deadman_and_cloexec`, `fake_bluez_cooler`, `fan_ewma_and_cpu_properties`, `hardware_backends`, `hardware_device_discovery`, `hardware_driver_contracts`, `hardware_fan_and_cooler`, `hardware_full_coverage`, `hardware_ioctl_bounds`, `hardware_platform_profile`, `hardware_probe_matrix`, `hardware_safety`, `hardware_sysfs_guards`, `hardware_traits`, `hardware_wave3_coverage`, `hardware_wave4_coverage`, `ioctl_abi`, `ioctl_preconditions`, `metrics_and_ble_fuzz_corpus`, `metrics_codec_and_ble_properties`, `nvml_device_lifecycle`, `nvml_edge_cases`, `nvml_error_handling`, `nvml_guard`, `nvml_memory_and_bdf`, `nvml_telemetry_abi`, `platform_backend`, `power_devices_and_tunables`, `rca_thermal_and_eintr_gates`, `sysfs_failure_matrix`, `sysfs_path_containment`, `telemetry_suite`, `uwcc_backend`, `vendor_detection`, `windows_power_display_lid`, `windows_wmi_backend`, `winrt_ble_cooler` |
| `ucc-dbus` | 15 | `a2_rc_004_regressions`, `auth_tests`, `contract_tests`, `dbus_auth_and_payloads`, `dbus_introspection_parity`, `dbus_ipc_pipe_auth_coverage`, `dbus_method_dispatch`, `dbus_security_limits`, `dbus_skeleton`, `dbus_wave3_coverage`, `dbus_wave4_coverage`, `ipc_framing`, `m16_superset_contract`, `named_pipe_ipc`, `v1_security_regressions` |
| `uccd` | 25 | `a2_backend_regressions`, `a2_lifecycle_regressions`, `backend_subsystems_wave3_coverage`, `backend_subsystems_wave4_coverage`, `daemon_concurrency_and_faults`, `daemon_integration`, `daemon_lid_and_reconcile`, `daemon_policies`, `daemon_security`, `dbus_charging_backend_wave3_coverage`, `dbus_charging_wave4_coverage`, `dbus_impl_and_charging_coverage`, `fault_matrix`, `import_check_corpus`, `m15_9_event_driven_workers`, `m16_facade_and_leases`, `orch_sleep_wave4_coverage`, `orchestrator_facade_and_sleep_coverage`, `profile_tx_and_rollback_coverage`, `profile_tx_rollback_wave3_coverage`, `profile_tx_wave4_coverage`, `sleep_orch_main_wave3_coverage`, `uwcc_backend_integration`, `v1_1_contracts`, `windows_service_lifecycle` |
| `ucc-cli` | 15 | `cli_coverage`, `cli_daemon_integration`, `cli_error_handling`, `cli_fan_and_dbus`, `cli_fan_payload_validation`, `cli_full_coverage`, `cli_hotkeys_json_readonly`, `cli_options_and_flags`, `cli_phase_a_regressions`, `cli_security`, `cli_tests`, `cli_v1_2_commands`, `cli_v1_regressions`, `cli_wave3_coverage`, `cli_wave4_coverage` |
| `ucc-desktop` | 11 | `desktop_full_coverage`, `desktop_wave3_coverage`, `desktop_wave4_coverage`, `pidfd_terminator`, `tray_actions`, `tray_lifecycle_and_timeouts`, `tray_menu`, `tray_reconnect`, `tray_security`, `tray_state_sync`, `window_activation` |
| `ucc-session-agent` | 7 | `session_agent_full_coverage`, `session_agent_integration`, `session_agent_wave3_coverage`, `session_agent_wave4_coverage`, `session_alerts_state`, `session_lid_and_display`, `session_refresh_and_timeouts` |
| `ucc-lighting` | 13 | `a1_rc008_lighting_regressions`, `hid_transport`, `hidraw_linux_transport`, `lighting_device_controls`, `lighting_full_coverage`, `lighting_hidraw_interface`, `lighting_protocol`, `lighting_safety`, `lighting_tests`, `lighting_wave3_coverage`, `lighting_wave4_coverage`, `phase1_lighting_fixes`, `windows_hid_transport` |
| `xtask` | 2 | `build_verification`, `xtask_gates` |
| **Total** | **198** | **12 workspace crates (unit + integration suites)** |

---

## 2. Kernel `uwcc-rs` `no_std` Unit Tests & UAPI ABI Checks

The out-of-tree `uwcc-rs` Rust kernel driver (`kernel/uwcc-rs/`) is verified outside Cargo via standalone `rustc` test harnesses, `rustfmt`, C11/C++20 UAPI ABI checks, and packaging checks (matching the `uwcc-kernel-uapi` CI job).

### Host `no_std` Unit Tests (24 Tests)

Compile and run the `ring_buffer` and `validation` modules directly with `rustc` (place outputs in an executable `$TMPDIR` on `noexec` `/tmp` systems):

```bash
OUT_DIR="${TMPDIR:-/tmp}"

# Format check
rustfmt --edition 2021 --check \
  kernel/uwcc-rs/src/uwcc_rs.rs \
  kernel/uwcc-rs/src/ring_buffer.rs \
  kernel/uwcc-rs/src/validation.rs

# Run no_std unit tests
rustc --edition 2021 -D warnings --test kernel/uwcc-rs/src/ring_buffer.rs -o "$OUT_DIR/uwcc_ring_buffer_test"
"$OUT_DIR/uwcc_ring_buffer_test"

rustc --edition 2021 -D warnings --test -o "$OUT_DIR/uwcc_validation_test" - << 'EOF'
#[path = "kernel/uwcc-rs/src/validation_gen.rs"]
mod validation_gen;
#[path = "kernel/uwcc-rs/src/validation.rs"]
mod validation;
EOF
"$OUT_DIR/uwcc_validation_test"
```

### C11 and C++20 UAPI ABI Layout Checks

Verify `kernel/uwcc-rs/include/uapi/uwcc.h` compiles cleanly under strict C11 and C++20 and preserves exact ioctl struct sizes (`uwcc_ec_reg` = 4, `uwcc_smrw` = 68, `uwcc_pwup` = 8, `uwcc_info` = 16, `uwcc_wmi_event` = 16, `uwcc_gpu_power` = 8, `uwcc_mux_state` = 8, `uwcc_heartbeat` = 24):

```bash
OUT_DIR="${TMPDIR:-/tmp}"

gcc -std=gnu11 -Wall -Wextra -Werror -pedantic -x c - -o "$OUT_DIR/uwcc_uapi_abi" << 'EOF'
#include <stddef.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include "kernel/uwcc-rs/include/uapi/uwcc.h"
_Static_assert(sizeof(struct uwcc_ec_reg) == 4, "uwcc_ec_reg");
_Static_assert(sizeof(struct uwcc_smrw) == 68, "uwcc_smrw");
_Static_assert(sizeof(struct uwcc_pwup) == 8, "uwcc_pwup");
_Static_assert(sizeof(struct uwcc_info) == 16, "uwcc_info");
_Static_assert(sizeof(struct uwcc_wmi_event) == 16, "uwcc_wmi_event");
_Static_assert(sizeof(struct uwcc_gpu_power) == 8, "uwcc_gpu_power");
_Static_assert(sizeof(struct uwcc_mux_state) == 8, "uwcc_mux_state");
_Static_assert(sizeof(struct uwcc_heartbeat) == 24, "uwcc_heartbeat");
int main(void) { return 0; }
EOF
"$OUT_DIR/uwcc_uapi_abi"

g++ -std=c++20 -Wall -Wextra -Werror -fsyntax-only -x c++ - << 'EOF'
#include <cstddef>
#include <cstdint>
#include <sys/ioctl.h>
#include "kernel/uwcc-rs/include/uapi/uwcc.h"
static_assert(sizeof(uwcc_ec_reg) == 4);
static_assert(sizeof(uwcc_smrw) == 68);
static_assert(sizeof(uwcc_pwup) == 8);
static_assert(sizeof(uwcc_info) == 16);
static_assert(sizeof(uwcc_wmi_event) == 16);
static_assert(sizeof(uwcc_gpu_power) == 8);
static_assert(sizeof(uwcc_mux_state) == 8);
static_assert(sizeof(uwcc_heartbeat) == 24);
EOF
```

### Kernel DKMS, Arch PKGBUILD, udev, and Module Config Checks

```bash
bash -n kernel/uwcc-rs/packaging/arch/PKGBUILD
bash -n kernel/uwcc-rs/packaging/arch/uwcc-dkms.install
bash -n kernel/uwcc-rs/dkms.conf
shellcheck -s bash -S warning kernel/uwcc-rs/packaging/arch/uwcc-dkms.install
shellcheck -s bash -S warning -e SC2034,SC2154 kernel/uwcc-rs/packaging/arch/PKGBUILD
test -s kernel/uwcc-rs/udev/99-uwcc.rules
test -s kernel/uwcc-rs/modprobe/uwcc-blacklist-tuxedo.conf
grep -qx 'uwcc_rs' kernel/uwcc-rs/modules-load/uwcc_rs.conf
```

---

## 3. C++ / Qt6 CTest, Python, and GNOME Suites

All CMake test builds compile with `-DCMAKE_CXX_FLAGS="-D_GLIBCXX_ASSERTIONS"` (and `-DUCC_WERROR=ON` in CI) to catch STL bounds violations and warnings. Use an executable out-of-tree build directory (avoid `/tmp` if mounted `noexec`). Note that `BUILD_TRAY` defaults to `OFF` and is deprecated/ignored per `ADR-03` (legacy Plasma C++ tray was removed in favor of Rust `ucc-desktop-tray`).

### Pre-Building Rust Interop & Importer Fixtures

Cross-language tests `test_rust_uccd_interop` and `test_gui_rust_e2e` launch the Rust daemon example `interop_daemon`, `test_import_check` invokes `ucc-import-check`, and session-agent tests invoke `ucc-session-agent`:

```bash
cargo build -p uccd --example interop_daemon --bin ucc-import-check -p ucc-session-agent --bin ucc-session-agent --locked
```

Pass the compiled binaries through `UCC_INTEROP_DAEMON_BIN` (defaults to `target/debug/examples/interop_daemon`), `UCC_IMPORT_CHECK_BIN` (defaults to building/locating `target/debug/ucc-import-check`), and `UCC_SESSION_AGENT_BIN` (defaults to `target/debug/ucc-session-agent`).

### Normal Suite (`-DUCC_READ_ONLY_PREVIEW=OFF`)

```bash
BUILD_DIR="${TMPDIR:-/tmp}/ucc-build-normal"

cmake -S . -B "$BUILD_DIR" -G Ninja \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo \
  -DCMAKE_CXX_FLAGS="-D_GLIBCXX_ASSERTIONS" \
  -DUCC_WERROR=ON \
  -DBUILD_GUI=ON \
  -DBUILD_GNOME=ON \
  -DBUILD_TESTS=ON
cmake --build "$BUILD_DIR" --parallel "$(nproc)"

# Automated ldd linkage invariant check for ucc-gui (M12.7 / ADR-01)
bash scripts/check_gui_ldd.sh "$BUILD_DIR/bin/ucc-gui"

# Full CTest run
UCC_INTEROP_DAEMON_BIN="${CARGO_TARGET_DIR:-target}/debug/examples/interop_daemon" \
UCC_IMPORT_CHECK_BIN="${CARGO_TARGET_DIR:-target}/debug/ucc-import-check" \
UCC_SESSION_AGENT_BIN="${CARGO_TARGET_DIR:-target}/debug/ucc-session-agent" \
  ctest --test-dir "$BUILD_DIR" --output-on-failure --parallel "$(nproc)"
```

#### Normal Suite Breakdown (`tests/CMakeLists.txt`)

`tests/CMakeLists.txt` registers **21** base CTest entries without optional JS runtimes (including `test_gui_ldd_invariants`), up to **25** when both `gjs` and `node` are installed (`22` with `gjs` only, `24` with `node` only); together with `libucc-dbus` (`libucc_dbus_async`) and `ucc-gui` (`test_gui_memory_lifetime`, `test_v1_gui_features`), the full CMake build registers **28** CTest targets:

- **2 `ucc-desktop-support` C++ unit tests**: `test_session_telemetry`, `test_process_terminator`.
- **6 Python CTest suites**:
  - `test_import_check` (invoked via `tests/run_import_check_test.sh`, exercising `tests/test_import_check.py` against `ucc-import-check`);
  - `test_sleep_install` (`tests/test_sleep_install.py`);
  - `test_contrib_packaging` (`tests/test_contrib_packaging.py`);
  - `test_badge_stats` (`tests/test_badge_stats.py`);
  - `test_arch_docs` (`tests/test_arch_docs.py`);
  - `test_pkgbuild_sha_only` (`tests/test_pkgbuild_sha_only.py`).
- **4 optional GNOME Shell tests**:
  - 1 GJS test (when `gjs` and `dbus-run-session` are installed): `test_gnome_async` (`tests/test_gnome_async.js` via `tests/run_gnome_async_test.sh`);
  - 3 Node.js tests (when `node` is installed): `test_gnome_launch` (`tests/test_gnome_launch.cjs`), `test_gnome_refresh` (`tests/test_gnome_refresh.cjs`), `test_gnome_extension_contracts` (`tests/test_gnome_extension_contracts.cjs`).
- **11 Qt6 GUI tests** (when `BUILD_GUI=ON` and `dbus-run-session` is installed):
  - `test_fan_curve_editor` (`QT_QPA_PLATFORM=offscreen`);
  - 5 shards of `test_gui_audit` (53 slots total: `test_gui_audit_profiles_cpu` [17], `test_gui_audit_dashboard_cooling` [7], `test_gui_audit_lighting_devices` [8], `test_gui_audit_monitor_theme` [12], `test_gui_audit_preview_gallery` [9]);
  - `test_gui_regressions` (29 regression slots in normal builds; compiled with `-DUCC_REPO_SOURCE_DIR="${CMAKE_SOURCE_DIR}"` so `n26_preview_mode_allows_readonly_webcam_sw_available` can reliably locate `libucc-dbus/PreviewMode.hpp` even in out-of-tree or `ccache` builds where `__FILE__` may be rewritten);
  - `test_gui_instance` (`QT_QPA_PLATFORM=offscreen`);
  - `test_gui_rust_e2e` (excluded when `UCC_READ_ONLY_PREVIEW=ON`);
  - `test_system_monitor` (excluded when `UCC_READ_ONLY_PREVIEW=ON`);
  - `test_app_logging`.
- **1 GUI `ldd` linkage invariant test**: `test_gui_ldd_invariants` (invokes `scripts/check_gui_ldd.sh $<TARGET_FILE:ucc-gui>`).
- **1 C++/Rust D-Bus client interop test**: `test_rust_uccd_interop` (excluded when `UCC_READ_ONLY_PREVIEW=ON`).

### Standalone Packaged Rust Runtime Verification (`-DUCC_PACKAGE_RUST_RUNTIME=ON`)

CI also validates the standalone packaged Rust runtime build separately:

```bash
BUILD_RUST_RT="${TMPDIR:-/tmp}/ucc-build-rust-runtime"

cmake -S . -B "$BUILD_RUST_RT" -G Ninja \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo \
  -DCMAKE_CXX_FLAGS="-D_GLIBCXX_ASSERTIONS" \
  -DUCC_WERROR=ON \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DBUILD_TESTS=ON
cmake --build "$BUILD_RUST_RT" --parallel "$(nproc)" --target ucc-gui test_gui_instance
bash scripts/check_gui_ldd.sh "$BUILD_RUST_RT/bin/ucc-gui"
ctest --test-dir "$BUILD_RUST_RT" -R "^test_gui_instance$" --output-on-failure
```

### Automated `ucc-gui` `ldd` Invariant Check (`M12.7` / `ADR-01`)

Per `M12.7` and `ADR-01`, the standalone `ucc-gui` binary must link only against `Qt6::{Core,Gui,Widgets,DBus,Charts}` and statically linked `libucc-dbus`. Automated verification runs through `scripts/check_gui_ldd.sh` and CTest target `test_gui_ldd_invariants`:

```bash
# Direct script invocation
bash scripts/check_gui_ldd.sh "$BUILD_DIR/bin/ucc-gui"

# Via CTest
ctest --test-dir "$BUILD_DIR" -R "^test_gui_ldd_invariants$" --output-on-failure
```

The check fails if `ldd` reports any missing (`not found`) shared object or any link to forbidden libraries:

- `KF6` (KDE Frameworks / Plasma)
- `QML` / `Qt6Qml` / `Qt6Quick`
- `Qt6Bluetooth`
- `libucc-dbus.so` (must be linked statically, never as a public shared library)

Equivalent manual shell check:

```bash
! ldd "$BUILD_DIR/bin/ucc-gui" | grep -qE 'not found|KF6|Qt6Qml|Qt6Quick|Qt6Bluetooth|libucc-dbus'
```

### Read-Only Preview Suite (`-DUCC_READ_ONLY_PREVIEW=ON`)

```bash
BUILD_PREVIEW="${TMPDIR:-/tmp}/ucc-build-preview"

cmake -S . -B "$BUILD_PREVIEW" -G Ninja \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo \
  -DCMAKE_CXX_FLAGS="-D_GLIBCXX_ASSERTIONS" \
  -DUCC_WERROR=ON \
  -DUCC_READ_ONLY_PREVIEW=ON \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DBUILD_TESTS=ON
cmake --build "$BUILD_PREVIEW" --parallel "$(nproc)" \
  --target test_gui_audit test_gui_regressions test_gui_instance test_app_logging ucc-gui

# Automated ldd check + targeted 4-test preview gate (matches CI; skips duplicate test_gui_ldd_invariants)
bash scripts/check_gui_ldd.sh "$BUILD_PREVIEW/bin/ucc-gui"
ctest --test-dir "$BUILD_PREVIEW" \
  --no-tests=error \
  -R "^(test_gui_audit_preview_gallery|test_gui_regressions|test_gui_instance|test_app_logging)$" \
  --output-on-failure --parallel "$(nproc)"
```

Under `-DUCC_READ_ONLY_PREVIEW=ON`:
- `test_gui_audit_preview_gallery` verifies write blocking (`previewMustBlockEveryWritePath`, `previewMustNotSaveLocalMonitorPreferences`), `test_gui_instance` verifies single-instance isolation, `test_app_logging` verifies preview logging, and `test_gui_ldd_invariants` verifies `ucc-gui` `ldd` invariants.
- `test_gui_regressions` runs a preview-safe 8-slot subset (`n12_mainwindow_ctor_avoids_sync_dbus_capability_calls`, `n13_keyboard_visualizer_avoids_blocking_detect_layout_in_ctor`, `n26_preview_mode_allows_readonly_webcam_sw_available`, `n31_fan_control_tab_disables_remove_for_builtin_profile`, `n28_sysfs_node_is_available_does_not_terminate_on_eacces`, `p0_14_monitor_tab_sticky_mark_click_no_sync_self_delete_uaf`, `p0_15_hardware_tab_accepts_null_parent_without_crash`, `m_gui_05_read_json_int_preserves_negative_gpu_clock_offsets`).
- Write-expecting targets (`test_gui_rust_e2e`, `test_system_monitor`, `test_rust_uccd_interop`) are gated out under `if(NOT UCC_READ_ONLY_PREVIEW)` (enforced by `test_n32_preview_ctest_separates_write_expecting_targets` in `tests/test_contrib_packaging.py`).

### Cross-Language Interop Tests (`test_rust_uccd_interop` and `test_gui_rust_e2e`)

Both suites execute via `dbus-run-session -- bash tests/run_rust_interop_test.sh <test-binary> <source-dir> [args...]`:

- `test_rust_uccd_interop`: verifies C++ `UccdClient` (`libucc-dbus`) compatibility against a live Rust `interop_daemon` (JSON contracts, signals, profile and policy mutations, isolated `UCC_INTEROP_CONFIG_DIR`).
- `test_gui_rust_e2e`: boots the full Qt6 `MainWindow` against the Rust `LiveUccdBackend` (`interop_daemon`), exercises all 10 sidebar sections (9 navigation tabs + About), Light/Dark theme switching, profile and lid-policy writes (`F45 Lid`), rejection of invalid commands without false success reporting, and write blocking under `UCC_READ_ONLY_PREVIEW=1`.

---

## 4. Packaging, Security & Repository Hygiene Checks

### Packaging & Contract Suite (`tests/test_contrib_packaging.py`)

Run standalone with `unittest` (or via CTest target `test_contrib_packaging`):

```bash
python3 -m unittest tests/test_contrib_packaging.py
```

This 17-test suite verifies:
- `R18` / `R19`: `sysfs_path_containment.rs` never silently skips when the `LD_PRELOAD` shim is inactive, and `tests/run_rust_interop_test.sh` preserves original `HOME/.cargo/bin` and `rust-toolchain.toml` selection;
- `N22` / `M-EXT-10`: legacy `ucc-tray/` remains removed and `BUILD_TRAY` defaults to `OFF` per `ADR-03`;
- `N32`: write-expecting CTest targets (`test_gui_rust_e2e`, `test_system_monitor`, `test_rust_uccd_interop`) are gated under `if(NOT UCC_READ_ONLY_PREVIEW)`;
- `M-PKG-06`: all `.github/workflows/*.{yml,yaml}` files declare explicit `permissions:` and never use unpinned `@main`/`@master` actions;
- `M12.7`: `scripts/check_gui_ldd.sh` CLI behavior, clean/forbidden `ldd` detection, CMake wiring without `KF6WindowSystem`/`KF6StatusNotifierItem` leakage, and `build.yml` coverage across all three GUI builds;
- `M13`: packaging manifests (`PKGBUILD`, `debian/control`, `ucc.spec`, `package.nix`, `flake.nix`) stay free of `KF6`, `QML`, `Qt6Bluetooth`, `Plasma`/`Breeze`, and retired `extra-cmake-modules`.

### Manifest Version Parity, Dependency Audit & Shell Hygiene

```bash
# 1. Version parity across manifests
cargo run -p xtask --locked -- check-versions

# 2. Supply-chain & vulnerability checks
cargo audit
cargo deny --locked check

# 3. Shell syntax & shellcheck
for script in scripts/*.sh tests/*.sh contrib/package-rust-vendor.sh run-preview.sh ucc.install PKGBUILD; do
  [ -f "$script" ] && bash -n "$script"
done
shellcheck -S warning scripts/*.sh contrib/package-rust-vendor.sh tests/*.sh run-preview.sh
shellcheck -s bash -S warning ucc.install
shellcheck -s bash -S warning PKGBUILD

# 4. Tracked-ignored files check (must produce empty output)
test -z "$(git ls-files -ci --exclude-standard)"
```

CI (`docs-hygiene`) additionally validates all JSON files under `docs/rust/`, `specs/**/*.json`, `evidence/**/*.json`, `ucc-gnome/metadata.json`, and `ucc-gui/resources/keyboard-layout.json`, and checks that all tracked source files (excluding `uccd/3rdparty/`, `target/`, and `docs/`) include an `SPDX-License-Identifier:` header within the first 10 lines.

---

## 5. CI Workflow Structure

The repository ships **8** GitHub Actions workflows (pinning all **17** unique actions across **106** `uses:` entries to 40-char commit SHAs with explicit `permissions: contents: read` and per-ref concurrency cancellation): `build.yml` and `windows-check.yml` (detailed below, triggering on `push` to `main`, `rust/migration`, `feat/**`, `fix/**`, `phase2/**`, `phase3/**`, and `polish/**`, on `pull_request`, and via `workflow_dispatch`), plus `codeql.yml` (CodeQL static analysis), `coverage.yml` (Codecov via `cargo-llvm-cov`), `formal-and-assurance.yml` (nightly TLA+ TLC model checks, `cargo-mutants`, sanitizers, and QEMU/KVM `tools/driver-in-vm` checks), `nix.yml` (Nix flake checks), `release.yml` (tag-driven release staging gated on `needs: [verify]`, running `--release` workspace tests with `CARGO_PROFILE_RELEASE_LTO=off` while release binaries keep `lto = "thin"`, `sim-mode-a`, `uwcc-rs` `no_std`, offline tarball smoke, Qt6 `ucc-gui` RelWithDebInfo + Preview `ldd`/CTest, `rust-msrv`, `windows-msvc-check` across 11 crates, `ucc-e6-verify` hybrid PQC gate, and canary `v*-rc.*` pre-release assets vs stable Arch Pages deployment), and `scorecard.yml` (OpenSSF Scorecard).

### `.github/workflows/build.yml` (`Build & Test`)

| Job | Runner / Toolchain | Scope |
| --- | --- | --- |
| `changes` | `ubuntu-24.04` | Runs `scripts/check_pkgbuild_sha_only.py` (`pkgbuild_sha_only`) to fast-path `PKGBUILD` `_release_sha256`-only PRs. |
| `docs-hygiene` | `ubuntu-24.04` | Tracked-ignored file check, JSON validation (`docs/rust/**/*.json`, `specs/**/*.json`, `evidence/**/*.json`, `ucc-gnome/metadata.json`, `ucc-gui/resources/keyboard-layout.json`), `scripts/check_arch_docs.py`, `scripts/badge_stats.py`, `tests/test_pkgbuild_sha_only.py`, `bash -n` & `shellcheck` across scripts/`PKGBUILD`/`ucc.install`, and `SPDX-License-Identifier` header check. |
| `security-audit` | `ubuntu-24.04`, Rust `1.99.1` | `cargo audit` (root & `tools/Cargo.lock`) and `cargo deny --locked check` (root & `tools/Cargo.toml`). |
| `uwcc-kernel-uapi` | `ubuntu-24.04`, Rust `1.99.1` | C11 (`gnu11`) and C++20 `uwcc.h` UAPI ABI layout assertions, `rustfmt --edition 2021 --check` on `kernel/uwcc-rs/src/{uwcc_rs,ring_buffer,validation}.rs`, `rustc --test` on `ring_buffer.rs` and `validation.rs` (with `validation_gen.rs`), and DKMS/udev/modprobe/`modules-load` checks. |
| `rust-primary` | `ubuntu-24.04`, Rust `1.99.1` | `cargo fmt --all -- --check`, `target/debug/xtask` (`check-versions`, `arch-check`, `baseline-check`, `phase2-check`, `phase3-check`, `semantic-check --inventory-only`, `parser-check`), `tools/Cargo.toml` `sim-mode-a` fmt/clippy/test/`ucc-e6-verify` + `tests/test_arch_docs.py`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `dbus-run-session -- cargo test --workspace --locked --no-fail-fast`. |
| `rust-interop-fixtures` | `ubuntu-24.04`, Rust `1.99.1` | Builds `interop_daemon`, `ucc-import-check`, and `ucc-session-agent` (`--locked`) and uploads them as the `interop-daemon` artifact for the CMake job. |
| `rust-msrv` | `ubuntu-24.04`, Rust `1.89.0` (`RUSTUP_TOOLCHAIN=1.89.0`) | Verifies `rustc 1.89.0` is active, runs `cargo clippy --workspace --locked -- -D clippy::correctness`, `dbus-run-session -- sh -c 'cargo test --workspace --locked --no-fail-fast'`, and `cargo test --manifest-path tools/Cargo.toml --workspace --locked --no-fail-fast`. |
| `build` | `ubuntu-24.04` (`needs: [changes, rust-interop-fixtures]`), matrix `Debug` & `RelWithDebInfo` | Builds and tests natively on `ubuntu-24.04` as unprivileged `runner` with `-DUCC_WERROR=ON -DCMAKE_CXX_FLAGS="-D_GLIBCXX_ASSERTIONS" -DBUILD_GUI=ON -DBUILD_GNOME=ON -DBUILD_TESTS=ON -DUCC_STRICT_TEST_DEPS=ON -DUCC_SESSION_AGENT_BIN=...`, runs `scripts/check_gui_ldd.sh` and full CTest (with `UCC_INTEROP_DAEMON_BIN`, `UCC_IMPORT_CHECK_BIN`, `UCC_SESSION_AGENT_BIN` & `UCC_REQUIRE_SESSION_AGENT_TEST=1`). On `RelWithDebInfo`, additionally verifies standalone `-DUCC_PACKAGE_RUST_RUNTIME=ON` and `-DUCC_READ_ONLY_PREVIEW=ON` builds and uploads `compile_commands.json`. |
| `publish-badges` | `ubuntu-24.04` (`main` push after all checks pass) | Generates Shields.io JSON badges via `scripts/badge_stats.py` and updates the orphan `badges` branch. |

### `.github/workflows/windows-check.yml` (`Windows Port & Cross-Platform Check`)

| Job | Runner / Trigger / Toolchain | Scope |
| --- | --- | --- |
| `changes` | `ubuntu-24.04`, `pull_request` only | Runs `scripts/check_pkgbuild_sha_only.py` (`pkgbuild_sha_only`) to skip Windows jobs on `PKGBUILD` `_release_sha256`-only PRs. |
| `linux-contract-tests` | `ubuntu-24.04`, `workflow_dispatch` only, Rust `1.99.1` | Runs Windows-seam contract tests on Linux: `ucc-dbus` (`named_pipe_ipc`, `ipc_framing`), `ucc-hardware` (`windows_wmi_backend`, `windows_power_display_lid`, `winrt_ble_cooler`), `ucc-lighting` (`windows_hid_transport`, `hid_transport`), `ucc-config` (`windows_platform_paths`), and `uccd` (`windows_service_lifecycle`). |
| `windows-gnu-cross-check` | `ubuntu-24.04`, Rust `1.99.1` | Cross-checks portable crates (`ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, plus `tools/Cargo.toml` crates `ucc-e6-registry` and `ucc-stand-ui`) for `x86_64-pc-windows-gnu` with `--locked`. |
| `windows-msvc-check` | `windows-2022`, Rust `1.99.1` | Native `cargo clippy --all-targets ... -- -D warnings`, `cargo test ... --no-fail-fast`, and CLI/tools builds for `ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, `ucc-e6-registry`, and `ucc-stand-ui` on `x86_64-pc-windows-msvc`. |

---

## 6. Isolated Test Harnesses

### Private System D-Bus

`tests/run_private_system_bus.sh` redirects the system bus address to an ephemeral session bus inside `dbus-run-session`:

```bash
dbus-run-session -- bash tests/run_private_system_bus.sh <command>
```

Environment variables set: `DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"` and `GIO_USE_VFS=local`. The wrapper `tests/run_rust_interop_test.sh` additionally creates isolated temporary `HOME` and `XDG_{CONFIG,DATA,STATE,CACHE}_HOME` directories while preserving access to the caller's Cargo/rustup toolchain, invokes `<test-binary>` as a child process (without `exec`) propagating extra arguments and exit code, and guarantees cleanup via `trap ... EXIT`.

### `LD_PRELOAD` C Fixtures (`stand-fixtures/`, `extra-fixtures/`)

Compile all shared fixture libraries into an executable directory with:

```bash
UCC_FIXTURES_DIR="${TMPDIR:-/tmp}/ucc-fixtures" cargo run -p xtask --locked -- build-fixtures
```

| Source | Artifact | Purpose & Control Environment Variables |
| --- | --- | --- |
| `extra-fixtures/open-ancestor.c` | `extra/open-ancestor.so` | Intercepts `open64` (`O_WRONLY`) on `UCC_E1_SWAP_OPEN_PATH`: renames parent directory `UCC_E1_SWAP_ANCESTOR` and replaces it with a symlink to `UCC_E1_SWAP_DESTINATION` (ancestor TOCTOU defense test) |
| `stand-fixtures/open-swap.c` | `stand/open-swap.so` | Intercepts `open64` (`O_WRONLY`) on `UCC_AUDIT_SWAP_TARGET`: performs `unlink` + `symlink` to `UCC_AUDIT_SWAP_DESTINATION` (target-file TOCTOU defense test) |
| `stand-fixtures/nvml.c` | `stand/libnvidia-ml.so.1` | Mock NVML tracking refcounts (`nvmlAuditRefCount`) and sleeping-GPU probes (`nvmlAuditSleepingProbes`). Controls: `UCC_E1_FIXTURE_SLOW_INIT`, `UCC_AUDIT_FAIL_FIRST_NVML_COUNT`, `UCC_E1_FIXTURE_REVERSED_ORDER`, `UCC_AUDIT_REVERSED_NVML_INDEX` |
| `extra-fixtures/nvml.c` | `extra/index/libnvidia-ml.so.1` | Extended mock NVML without `nvmlDeviceGetHandleByPciBusId_v2` (index fallback, hotplug swap via `UCC_E16_FIXTURE_HOTPLUG_FROM`/`TO`, `UCC_E16_FIXTURE_FORWARD_ORDER`) |
| `extra-fixtures/nvml.c` (`-DAUDIT_WITH_BDF`) | `extra/bdf/libnvidia-ml.so.1` | Mock NVML with `nvmlDeviceGetHandleByPciBusId_v2` and `nvmlAuditBdfCalls` counter (`UCC_E16_FIXTURE_REFUSE_BDF`, BDF routing fallback test) |

### Isolated Mock BlueZ Water Cooler

`crates/ucc-hardware/tests/fake_bluez_cooler.rs` registers mock `org.bluez.Device1` (`name = "LCT21001-TEST"`, Nordic UART Service UUID) and `org.bluez.GattCharacteristic1` (TX/RX) objects on a private D-Bus session bus, testing the full `BluezCoolerClient` connect, LCT protocol exchange, and retry lifecycle without a physical Bluetooth adapter:

```bash
dbus-run-session -- cargo test -p ucc-hardware --test fake_bluez_cooler --locked
```

### Non-Root Hyprland / Wayland Verification

User-session clients (`ucc-gui`, `ucc-desktop-tray`, `ucc-session-agent`) run strictly as an unprivileged user:

- In headless environments (CI, SSH), `QT_QPA_PLATFORM=offscreen` is set automatically for `test_fan_curve_editor`, `test_gui_instance`, and inside `tests/run_gui_audit_test.sh`.
- Hyprland refresh-rate logic (`hyprctl` mode updates preserving resolution, scale, position, and color profile) and `org.freedesktop.Notifications` integration are verified without root or a live compositor via `ucc-session-agent` integration tests (`dbus-run-session -- cargo test -p ucc-session-agent --locked`).
- On a live Wayland session, verify: window focus activation from tray click (`XDG_ACTIVATION_TOKEN`), single-instance lock for `ucc-session-agent`, power-source transition notifications (AC / Battery / USB-C), and display refresh-rate switching only after explicit confirmation or profile change.

---

## 7. Hardware Acceptance Checklist

### A. Non-Destructive Checks

Run before any writes to hardware registers:

1. Kernel driver node and daemon status:
   ```bash
   ls -l /dev/tuxedo_io /dev/uwcc 2>/dev/null || true
   systemctl status uccd.service --no-pager
   ```
2. Read-only EC fan sensor audit:
   ```bash
   sudo /usr/lib/ucc/ucc-hardware --audit
   ```
3. Daemon telemetry and policy status via CLI:
   ```bash
   ucc-cli status
   ucc-cli power status
   ucc-cli devices status
   ucc-cli lightbar status
   ```
4. Read-Only Preview verification: run `./run-preview.sh`, navigate across all tabs, and confirm `/etc/ucc/settings` and hardware registers remain unmodified.

### B. Live Hardware Checks

1. **Discrete NVIDIA GPU D3cold Sleep (`ADR-04`)**:
   - In `Power & Devices`, disable **Keep NVIDIA awake (Blackwell workaround)** and apply the policy.
   - Confirm PCI runtime power control is `auto`, persistence mode is off, and with no active GPU workloads or external displays on NVIDIA the status transitions to `suspended`:
     ```bash
     cat /sys/bus/pci/devices/<NVIDIA_BDF>/power/control
     cat /sys/bus/pci/devices/<NVIDIA_BDF>/power/runtime_status
     ```
   - Verify background `uccd` telemetry does not wake a suspended GPU (NVML polling interval under `auto` is at least 16 s, and probes are skipped while `runtime_status` is `suspended`).

2. **BLE Water Cooler (`LCT22002` / `LCT21001`)**:
   - Confirm device visibility in `bluetoothctl` and connection through `uccd`.
   - Verify mode switching (`Auto` / `Manual`), fan duty and pump voltage updates, and that opening manual controls in `ucc-gui` does not stop active cooling.
   - Verify automatic recovery after a transient Bluetooth disconnect.

3. **Suspend / Resume Cycle**:
   - Confirm `uccd-sleep.service` is enabled (`systemctl is-enabled uccd-sleep.service`).
   - Switch to a manual mode (or enable the water cooler), run `systemctl suspend`, and resume.
   - Inspect `journalctl -u uccd-sleep.service -u uccd.service -b`:
     - `ucc-sleep prepare` applied `WakeupPolicy`, wrote `/run/ucc/sleep-state.json`, and stopped `uccd.service`;
     - `ucc-sleep resume` started `uccd.service`, `uccd` restored saved state after claiming the bus name during hardware activation, and `/run/ucc/sleep-state.json` was removed.

4. **CPU, Fans, and Lighting**:
   - Verify `cpu.enabledCores` (individual P/E core toggles, kernel-locked `cpu0` preservation, restoration of all cores on daemon stop).
   - Verify emergency firmware fan fallback: `sudo /usr/lib/ucc/ucc-hardware --fan-auto` (exit code `0`).
   - Verify per-key keyboard backlight (physical LED IDs) and Lightbar (color changes and clean animation termination).

---

## 8. `v1.3 → v2.0.0 GA` Zero-Defect Engineering Standard (`C14` / `0 P0–P3`)

Starting in `v1.3` (after `v1.2.1` closes the 14 Wave 12 P0 blockers and re-attests `STAND.DRIVER`/`STAND.TIER2`), verification ratchets to **0 P0 / 0 P1 / 0 P2 / 0 P3** (`ARCHITECTURE_CONTRACTS.md#c14`, `FINAL_ROADMAP.md` `G-CODE-STD` / `G-FORMAL` / `G-COVERAGE` / `G-LAYER-FREEZE`):

### Ratchet Lock-In (Blocking on PR)
- **Root `clippy.toml` & `[workspace.lints.clippy]`:** `disallowed-methods` for raw `std::fs::{read,read_to_string,write}`, `File::{open,create}`, `Path::{is_file,is_dir,exists}`, `Instant::now`, and `SystemTime::now` outside verified `O_NOFOLLOW`/`RealClock` adapters; `unwrap_used`, `expect_used`, `panic`, `cast_possible_truncation`, `cast_sign_loss`, `undocumented_unsafe_blocks`, and `cognitive_complexity` (`threshold = 10`) set to `deny` in production (`allow-unwrap-in-tests = true`).
- **`xtask arch-check` / `phase3-check` / `test-hygiene`:** restrict `CLOCK_HYGIENE` bypass marker strictly to `CLOCK_BOUNDARY_ADAPTER_REL`; scan `O_NOFOLLOW` literals (`0o400000`, `0x20000`, `131072`, `1 << 17`) across `crates/`, `kernel/`, and `tools/`; forbid `UseTree::Glob` in `ucc-safety-contract`; enforce `file ≤ 500 LOC`, `fn ≤ 60 LOC`, `CC ≤ 10` (ratchet allowlist for legacy files); forbid synchronization `sleep()` in tests (remove the 13 `sleep()` calls in `crates/ucc-cli/tests/`, keeping an explicit allowlist only for the 8 real-timeout `ucc-hardware` tests).
- **Fail-closed `rc-gate`:** `scripts/check_arch_docs.py --mode rc-gate` must enforce `verify_revision=True` with a real `expected_revision` and mandatory `ucc-e6-verify` PQC signature verification; tighten `tests/test_arch_docs.py:7237` to assert the missing-verifier error directly without a broad `or "rc-gate evidence check"` fallback.
- **Frozen Qt6 safety fence (`ucc-gui/`, `libucc-dbus/`):** run `clang-tidy` via `compile_commands.json` (banning `QMessageBox::exec/warning/information` and unchecked `.toInt()`/`.toDouble()`), full CTest ASan/UBSan, and a dedicated TSan job for async/interop tests until Qt6 removal in `v2.0.0 GA`.
- **Kernel C / UAPI (`kernel/uwcc-rs/`):** add Sparse (`C=1`), Smatch, and Coccinelle checks to `uwcc-kernel-uapi`, and build the QEMU/KVM `driver-in-vm-qemu` guest with **KASAN**, **KCSAN**, **Lockdep** (`CONFIG_PROVE_LOCKING`), and `CONFIG_DEBUG_ATOMIC_SLEEP`.

### Formal Verification, Fuzzing, Coverage & Mutation Gates (`verification/` workspace)
| Track | Tooling | Mandatory Scope | Gate Threshold |
| --- | --- | --- | --- |
| **Bounded Proofs** | `cargo-kani` (nightly) | `WriteState` DAG, `write_state_reachable`, `deserialize_rounded_temp`, `is_valid_temperature_c`, `LeaseManager` anti-resurrection, `charging` bounds, `V12` ban | **0** counterexamples |
| **Concurrency** | `loom` | `FenceState` + `p0_latch`, `OneShotReply`, `idempotency_cv` waiter loop, `StateStore` `ArcSwap` | **0** races / deadlocks |
| **TLA+ / TLC** | `tla2tools.jar` | `ucc_core_arbiter_lifecycle.tla` + `TxJournal` replay/recovery | **0** invariant violations |
| **Fuzzing** | `cargo-fuzz` + LibFuzzer | `TxJournal::replay_and_recover`, `ActionRequest` JSON/DTO, BLE LCT21001/LCT22002 codec, `ucc-config` import, `ucc-dbus` IPC framing, `uwcc-rs` `validation.rs` | ≥10 min/target nightly, **0** crashes/OOM |
| **Sanitizers** | `Miri` + `TSan` + `ASan` | `Miri` on `ucc-hardware`/`ucc-lighting` helpers; `TSan`/`ASan` on `ucc-daemon-core`, `ucc-hardware`, `uccd` | **0** UB / data races |
| **Branch / MC-DC** | `cargo-llvm-cov --branch` | Critical safety core (`arbiter`, `state`, `lease`, `tx`, `journal`, `telemetry`, `cooler`, `cooling`, `sysfs`, `nvml`) | `v1.3`: ≥90% line / ≥80% branch (blocking); `v2.0.0 GA`: ≥95% / ≥90% / **100% MC-DC** on D1–D22 |
| **Mutation** | `cargo-mutants` + `dm-flakey`/`strace` | `ucc-contracts`, `ucc-core`, `ucc-daemon-core`, `ucc-hardware`, `ucc-safety-contract`, `ucc-sim-verify` + `M16` `fsync` | `v1.3`: ≥85% kill-rate (blocking); `v2.0.0 GA`: ≥92% on core/contracts/daemon-core, `M16` verified |

*`release.yml` gate:* make `formal-and-assurance.yml` a mandatory `needs:` dependency before publishing `v2.0.0` tags.

