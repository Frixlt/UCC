# UCC v1.2.0 — Agent 2 Wave RCA: Systemic Root Cause Elimination Report

> **Ownership & Sign-off Notice:** Authored by **Agent 2 (Daemon Runtime, IPC/D-Bus, Config, CLI, Desktop, Session Agent, Qt GUI, GNOME Extension & Debian Packaging)** on branch `phase3/v1.2.0` (base commit `ee5af4fb`). Requires architecture documentation owner sign-off prior to release freeze.

---

## 1. Executive Summary & Convergence Statistics

Following Rounds 13–16 cold-eyes audits (R1–R10 from scratch), Agent 2 transitioned from local symptom patching to **Wave RCA (Systemic Root Cause Elimination)** targeting five recurring root causes (**RC-1** through **RC-5**) plus all four Cross-Agent Handoff items from Agent 1's `HIGH_ASSURANCE_CORE_REPORT.md` (**HA09-2**, **HA09-4**, **HA09-5**, **HA-11**).

### Round-by-Round Audit Statistics (Rounds 13–16)

| Round | Total Findings | P0 / P1 / P2 / P3 | New Unique | Repeated Class | Regressions from Prior Fixes | Cross-Component | Clean Subzones (`0/0/0/0`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| Round 13 (`846936c0`) | 79 | `0 / 22 / 27 / 30` | 79 | — | 0 | 14 | 0 / 10 |
| Round 14 (`b3e15096`) | 46 | `0 / 6 / 21 / 19` | 15 | 25 | 2 | 6 | 0 / 10 |
| Round 15 (`53abae74`) | 30 | `0 / 3 / 12 / 15` | 8 | 19 | 1 | 4 | 1 / 10 (`R3`) |
| Round 16 (`ee5af4fb`) | 27 | `0 / 6 / 12 / 9` | 6 | 18 | 1 | 5 | 3 / 10 (`R2`, `R5`, `R6`) |

---

## 2. Systemic Root Causes Eliminated (RC-1 through RC-5)

### RC-1 — Unified Mutation Gateway (`uccd`)
- **Broken Invariant:** Over 212 manual inline checks (`is_read_only_preview`, `allows_mutation`, `is_profile_journal_blocked`, `is_ec_poisoned`, `cooler_suspending`, `write_aborted_by_shutdown`) were scattered across `crates/uccd/src/backend/dbus_impl.rs`, causing individual mutators to omit flags (e.g., EC poison or journal durability).
- **Systemic Fix:**
  - Introduced SSOT `pub enum MutationGatePolicy { PreLock, PreLockWithJournal, UnderHwLock }` and `LiveUccdBackend::check_mutation_gate(&self, policy: MutationGatePolicy) -> Result<(), &'static str>` in `crates/uccd/src/backend.rs`.
  - Migrated all direct D-Bus mutators in `crates/uccd/src/backend/dbus_impl.rs` to `self.check_mutation_gate(...)` (preserving `SupersededReconciled` and `commit_direct_charging_*` contracts).
  - Closed two previously missed `is_ec_poisoned()` gaps in `set_display_brightness` and `enable_water_cooler`.
- **Measured Duplication Reduction (`crates/uccd/src/backend/dbus_impl.rs`):**
  - `is_read_only_preview`: **41 → 2** (`-95.1%`)
  - `allows_mutation`: **61 → 9** (`-85.2%`)
  - `write_aborted_by_shutdown`: **24 → 2** (`-91.7%`)
  - `is_profile_journal_blocked`: **39 → 20** (`-48.7%`)
  - `cooler_suspending`: **25 → 17** (`-32.0%`)
  - `is_ec_poisoned`: **22 → 16** (`-27.3%`)
  - **Total inline guard checks:** **212 → 66 (`-68.9%`)**, replaced by **62** unified `check_mutation_gate(...)` calls.
- **Automated Regression Gates:**
  - Matrix test `rca_ssot_mutation_gate_blocks_mutators_across_blocked_states` (`crates/uccd/tests/a2_backend_regressions.rs`) covering `EcPoisoned`, `CoolerSuspending`, `ShuttingDown`, `JournalBlocked` across all policies and key mutators.
  - Structural architecture guard `rca_arch_guard_ssot_mutation_gateway_and_policy_invariants` (`crates/uccd/tests/daemon_policies.rs`) preventing new bypasses.

### RC-2 — Unified Qt Async Lifecycle (`ucc-gui`)
- **Broken Invariant:** 14 separate `m_*Gen` counters and 8 `m_*Busy`/`m_*InProgress` flags were manually managed across `MainWindow`, `KeyboardTab`, `FanControlTab`, `LightbarTab`, and `CpuCoreSelectionWidget`, producing 9 of 27 findings in Round 16 (stale callback overwrites, unreset busy flags on disconnect, dirty-state clobbering).
- **Systemic Fix:**
  - Created compact header-only `ucc-gui/inc/AsyncOpSlot.hpp` (`AsyncOpSlot`: separate write/read generation fencing, `connEpoch` overloads, busy state, `begin()`, `beginRead()`, `isCurrent()`, `isCurrentRead()`, `finish()`, `reset()`).
  - Deployed **32** `AsyncOpSlot` instances post-Round-17 across `MainWindow` (9), `FanControlTab` (6), `DashboardTab` (5), `LightbarTab`/`LogoTab` (4), `MonitorTab` (3), `HardwareTab` (2), `CpuCoreSelectionWidget` (1), `PowerDevicesTab` (1), and `BatterySettingsWidget` (1) (correcting the earlier Wave RCA tally that had overcounted `#include` lines), backed by centralized disconnect/owner-change reconnect resets.
- **Automated Regression Gate:** `asyncOpSlotDisconnectAndDirtyInvariants()` in `tests/test_gui_regressions.cpp`.

### RC-3 — Cross-Platform Parity (Windows / Linux)
- **Systemic Fixes Applied:**
  - `crates/uccd/Cargo.toml`: moved `nix` from unconditional `[dependencies]` into `[target.'cfg(unix)'.dependencies]` and gated all Unix-only imports/APIs in `sleep_state.rs`, `backend.rs`, `main.rs`, `bin/ucc-sleep.rs`, `examples/interop_daemon.rs` (enforced by `rca_arch_guard_ssot_mutation_gateway_and_policy_invariants`).
  - `crates/ucc-dbus/src/named_pipe.rs`: implemented `Win32NamedPipeConnection::pre_read_caller_identity()` via `GetNamedPipeClientProcessId` + `OpenProcessToken` + `CheckTokenMembership` (`SY`/`BA`) so privileged reserved worker slots are reachable under local DoS.
  - `crates/ucc-config/src/{persistence,import}.rs`: unified `pub(crate) fn is_reparse_point_or_symlink` and `pub(crate) fn open_nofollow_read` (`FILE_FLAG_OPEN_REPARSE_POINT` / `FILE_ATTRIBUTE_REPARSE_POINT` on Windows, `O_NOFOLLOW | O_NONBLOCK` on Unix), reducing duplicated `FILE_ATTRIBUTE_REPARSE_POINT` checks in `import.rs` from **2 → 0 (`-100%`)**.
- **Blocked Native Windows Checks (Handoff to Agent 4):**
  - **BLOCKED in offline Linux VM:** `x86_64-pc-windows-msvc` and `x86_64-pc-windows-gnu` rustup targets and `x86_64-w64-mingw32-gcc` are not installed (`rustup target list --installed` reports only `x86_64-unknown-linux-gnu`). Native Windows MSVC compilation, GNU cross-check, and live Win32 Named Pipe ACL/impersonation runtime tests are logged for Agent 4 CI runners.

### RC-4 — Unified Contract and Policy Layer (`ucc-dbus`, `uccd`, `ucc-config`)
- **Systemic Fixes Applied:**
  - Unified SSOT constants `MAX_JSON_PAYLOAD_BYTES` (`256 KiB`) and `MAX_IDENTIFIER_BYTES` (**`64`**) in `crates/ucc-dbus/src/lib.rs`, referenced by both `interface.rs` and `ipc.rs`.
  - Exposed SSOT `method_privilege(method: &str) -> Option<PrivilegeLevel>` across `ucc-dbus`, preserving payload-sensitive privilege elevation in M16 `ExecuteActionJSON`.
  - Harmonized GPU power offset bounds via the SSOT `NVIDIA_POWER_OFFSET_RANGE` (`-50..=100 W`) in `crates/ucc-dbus/src/lib.rs`, shared across `crates/ucc-dbus/src/interface.rs`, `crates/ucc-dbus/src/ipc.rs`, and `crates/uccd/src/backend/nvml_cache.rs`.
- **Automated Regression Gate:** `rca_dbus_and_ipc_privilege_and_method_parity` in `crates/ucc-dbus/tests/dbus_introspection_parity.rs` and `rca_ssot_symlink_rejection_across_persistence_and_import` in `crates/ucc-config/tests/config_security.rs`.

### RC-5 — Deterministic Test Infrastructure
- **Systemic Fixes Applied:**
  - Scoped deterministic synchronization across `uccd`, `ucc-dbus`, `tests/test_gui_regressions.cpp`, and `tests/test_gui_audit/*`: replaced tight wall-clock thresholds and unsynchronized `sleep`/`QTest::qWait` calls with channel/barrier waits, `QTest::qWaitForWindowExposed`, and `QTRY_VERIFY_WITH_TIMEOUT` / `QTRY_COMPARE_WITH_TIMEOUT` on observable daemon/widget state (while retaining bounded intentional waits where debounce/polling intervals are directly under test).
  - Enforced CI fail-closed (`CI` / `GITHUB_ACTIONS` alongside `UCC_REQUIRE_*`) instead of silent `return;` / `QSKIP` in `ucc-config`, `libucc-dbus`, and `tests/test_gui_*`.
  - Implemented `HA09-2` thermal watchdog test using deterministic `MockClock` (zero `sleep`).

---

## 3. Cross-Agent Handoff Closure (`HIGH_ASSURANCE_CORE_REPORT.md` — Agent 1)

Compatibility verified against `origin/ha/agent1-core-v1.2.0` (`95708101`): zero breaking API changes; all Agent 1 additions are strictly additive.

| Handoff ID | Priority | Scope | Status | Verification |
| :--- | :---: | :--- | :---: | :--- |
| **HA09-2** | P1 | Production wiring of `TelemetryStore` 3s sensor watchdog & `ThermalSafetyState` in `facade.rs`, `cooling.rs`, `orchestrator.rs` (blocks manual fan/WC overrides during `SensorInvalid`/`Emergency`, allows auto-restore) | **CLOSED** | `ha09_2_thermal_watchdog_three_second_escalation_and_recovery` (`m16_facade_and_leases.rs`) |
| **HA09-4** | P2 | Charging thresholds aligned to `20..=95` / `20..=100` (`start < end`) in `dbus_impl.rs`, `charging.rs`, `crates/ucc-config/src/manager.rs` + `PlatformBackend::set_charge_thresholds` EC fallback with readback & rollback | **CLOSED** | `ucc-config` + `uccd` integration & regression suites PASS |
| **HA09-5** | P2 | GPU power offset bounds aligned from `-1000..=1000 W` to `-50..=100 W` in `crates/ucc-dbus/src/interface.rs` & `crates/uccd/src/backend/nvml_cache.rs` | **CLOSED** | `rca_arch_guard_ssot_mutation_gateway_and_policy_invariants` + `ucc-dbus`/`uccd` tests PASS |
| **HA-11** | P3 | Fractional `tablePump.temp` (`f64::round()`, rejecting non-finite) aligned in `crates/ucc-config/src/import.rs` | **CLOSED** | `ha11_merge_tcc_table_pump_accepts_finite_float_temp_and_rejects_non_finite` (`offline_import.rs`) |

---

## 4. Verification Status & Handoff to Agent 4

- **Local Verification (100% PASS):**
  - `sh -n debian/ucc.postinst debian/ucc.postrm` — PASS
  - `cargo fmt --all -- --check` — PASS
  - `cargo clippy -p ucc-config -p ucc-dbus -p ucc-cli -p ucc-desktop -p ucc-session-agent -p uccd --all-targets -- -D warnings` — PASS (0 warnings)
  - Rust test suites across 6 crates (`ucc-config`, `ucc-cli`, `ucc-desktop`, `ucc-session-agent`, `ucc-dbus`, `uccd` — `718+` tests total; `uccd` alone has `280+` tests) — PASS
  - `cargo run -p xtask -- phase3-check` — PASS (`UCCD_FACADE_COMPLEXITY`: 11 fields `<= 12`)
  - CMake Debug (`-DBUILD_GUI=ON -DBUILD_TESTS=ON`) + CTest (`27/27`) — PASS
- **Handoff to Agent 4 (CI / Windows Runners):**
  1. **Windows MSVC & GNU Cross-Check (`RC-3` BLOCKED locally):** Run `cargo check --target x86_64-pc-windows-msvc` / `x86_64-pc-windows-gnu` and native Windows Named Pipe ACL/impersonation + `FILE_ATTRIBUTE_REPARSE_POINT` tests on a Windows runner.
  2. **GNOME Async Test (`test_gnome_async`):** Install `gjs` on Linux CI runner so `test_gnome_async` executes unconditionally.
  3. **Post-Wave RCA Gate:** Full independent cold-eyes Round 17 (`R1–R10` from scratch) completed and closed below.

### Round 17 Cold-Eyes Audit Closure (`P0=0 P1=13 P2=17 P3=11`, 41 Findings)

Round 17 audited all 10 subzones from scratch (`41` findings: `0` P0, `13` P1, `17` P2, `11` P3) and closed all items with systemic guard hardening:
- **Daemon & Mutation Gate (`uccd`):** Closed remaining `check_mutation_gate` / EC-poison / shutdown / journal-durability edge cases and tightened thermal/cooling safety invariants.
- **D-Bus & IPC Contract Parity (`ucc-dbus`):** Enforced SSOT bounds (`MAX_IDENTIFIER_BYTES = 64`, `NVIDIA_POWER_OFFSET_RANGE = -50..=100 W`) and privilege/input validation parity across `interface.rs`, `ipc.rs`, and `nvml_cache.rs`.
- **Qt Async Lifecycle (`ucc-gui`):** Split `AsyncOpSlot` write vs. read generations (`isCurrent` / `isCurrentRead` plus `connEpoch` overloads) so concurrent reads cannot invalidate in-flight writes or strand `busy`, expanded `AsyncOpSlot` coverage to 32 slots across 9 widgets/tabs, and hardened disconnect/owner-change reconnect resets.
- **Deterministic Test Suites & Docs:** Eliminated remaining unsynchronized `QTest::qWait` / timing races in `tests/test_gui_audit/*` and `tests/test_gui_regressions.cpp`, expanded `AsyncOpSlot` and tab disconnect/reconnect regression tests, and reconciled all report counts and SSOT references.
