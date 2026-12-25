# UCC v1.2.0 — High-Assurance Core Engineering Report (Agent 1 — Wave HA)

> **Ownership & Sign-off Notice:** Authored by **Agent 1 (Core & Hardware Engineering)** on branch `ha/agent1-core-v1.2.0` (base `origin/phase3/v1.2.0` @ `b3e1509`). Requires architecture documentation owner sign-off prior to merge into `phase3/v1.2.0` / `main`.
>
> **Engineering Standard Scope:** Applies engineering rigor inspired by DO-178C DAL A, DO-333, DO-330, ARP4754B, ARP4761A, and IEC 61508 SIL 4 (deterministic boundedness, formal state-machine verification, FMEA/FTA, lock-hierarchy proof, FFI/UB elimination, semantic mutation testing, MC/DC boolean analysis, and reproducible latency benchmarks). **This report makes no claim of formal regulatory compliance or third-party certification.**

---

## 1. Scope, Baseline & Evidence Binding

- **Branch:** `ha/agent1-core-v1.2.0`
- **Base Commit:** `b3e1509` (`origin/phase3/v1.2.0`)
- **HA-11 Regression Closure Commit:** `be00e59`
- **Initial Wave HA Code & Suites Commit:** `2647286`
- **Cold-Eyes Verified Code & Suites Commit (Wave HA):** `0192738` (final Wave HA doc commit: `9570810`)
- **Wave HA+ Proof & Verification Closure Commit:** `ab016ef` (initial Wave HA+ commit: `8ca02e8`) (see companion [`HIGH_ASSURANCE_CORE_PROOF_REPORT.md`](./HIGH_ASSURANCE_CORE_PROOF_REPORT.md))
- **Toolchain:** `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `x86_64-unknown-linux-gnu` (stable)
- **Checked Components (Agent 1 Ownership — 5 Crates):**
  1. `crates/ucc-contracts/` (`#![forbid(unsafe_code)]`, 0 `unsafe` blocks)
  2. `crates/ucc-core/` (`#![forbid(unsafe_code)]`, 0 `unsafe` blocks)
  3. `crates/ucc-daemon-core/` (`#![forbid(unsafe_code)]`, 0 `unsafe` blocks; 23/23 source files `<= 800` non-test LOC)
  4. `crates/ucc-hardware/` (Unix + Windows hardware backends, FFI, EC/UWCC, NVML, DRM KMS, EFI, BLE cooler, fan/CPU controllers)
  5. `crates/ucc-lighting/` (Linux hidraw + Windows HID lighting transports, `HandleSlotCache`)
- **Gate Status at `ab016ef`:**
  - `cargo fmt --all -- --check`: **PASS**
  - `cargo clippy -p ucc-contracts -p ucc-core -p ucc-daemon-core -p ucc-hardware -p ucc-lighting --all-targets -- -D warnings`: **PASS** (0 warnings)
  - `cargo test -p ucc-contracts -p ucc-core -p ucc-daemon-core -p ucc-hardware -p ucc-lighting`: **PASS** (0 failed)
  - `cargo run -p xtask -- arch-check`: **PASS** (`CLOCK_HYGIENE`: 117 files, 0 violations; `NO_SIM_DEPS_IN_PROD_LOCK`: 134 packages, 0 violations)
  - `cargo run -p xtask -- phase3-check`: **PASS** (`DAEMON_CORE_FILE_LOC_LIMIT`: 23/23, `PROD_LOCK_NO_SIM_OR_UI_DEPS`: 134/134, `TOOLS_WORKSPACE_HYGIENE`: 57/57, `REQUIREMENTS_TRACEABILITY_PRESENT`: 47/47)

---

## 2. HA-01 — Formal Verification & Model-to-Code Traceability

### 2.1 Methodology & Tooling Status
- **Production-Code Deterministic Model Checker (`crates/ucc-daemon-core/tests/ha_formal_model_check.rs`, commit `2647286`):** Executes exhaustive state-space and interleaving checks directly against the real production types (`HardwareArbiter`, `StateStore`, `LeaseManager`, `TxJournal`, `LifecycleCoordinator`, `WriteState`) — zero shadow models.
- **External Model Checkers (`TLA+/TLC`, `Kani`, `Loom`):** **BLOCKED** in this offline stable-only VM (`tlc` and `cargo-kani` binaries absent; `loom` prohibited from root `Cargo.lock` by `NO_SIM_DEPS_IN_PROD_LOCK`). Logged in **Section 14 (Handoff to Agent 4)** for dedicated CI/nightly toolchain execution.

### 2.2 Mandatory 12 Formal Properties & Verification Results

| Prop | Contract | Property Statement | Production Code Mapping | Verification Result (`2647286`) |
| :--- | :---: | :--- | :--- | :--- |
| **P01** | `C01` | Single-writer EC fencing & monotonic epoch; stale `FencingToken` stays cancelled even after `engage_p0_fence` + `claim_ownership` | `arbiter.rs:116-134,367-427` | **VERIFIED** (`ha01_p1_p2_fencing_epoch_monotonicity_and_p0_preemption`) |
| **P02** | `C02`, `C03` | P0 safety work strictly preempts queued P1/P2 work on the same domain without prematurely dropping P1 | `arbiter_queue.rs:268-295`, `arbiter.rs:534-580` | **VERIFIED** (`ha01_p1_p2_fencing_epoch_monotonicity_and_p0_preemption`) |
| **P03** | `C02` | Lifecycle state machine transitions cleanly (`Starting -> Running -> ShuttingDown -> Stopped`); `Stopped` is terminal | `lifecycle.rs:80-330` | **VERIFIED** (`ha01_p3_p4_p11_p12_lifecycle_m16_order_and_bounded_p0_lane`) |
| **P04** | `C01`, `C02` | Ownership state transitions (`Free -> Claimed -> Revoking/Fenced -> Free`, `Poisoned` terminal) | `arbiter.rs:367-435` | **VERIFIED** (`ha01_p3_p4_p11_p12_lifecycle_m16_order_and_bounded_p0_lane`) |
| **P05** | `C05` | 11-state `WriteState` graph is a strict DAG (0 cycles), all states reachable from `NotStarted`, `is_terminal` == out-degree 0, `TxJournal` rejects backwards regressions | `ucc-core/src/execution.rs:100-145`, `journal.rs:410-445` | **VERIFIED** (`ha01_p5_write_state_dag_exhaustive_and_journal_transition_soundness`, 11×11 Floyd-Warshall + journal test) |
| **P06** | `C05` | `StateStore` RYW + stale P4 telemetry guard rejects every stale `(committed_gen, committed_at_ns, sample_started_at_ns, sampled_gen)` tuple | `state.rs:656-760` | **VERIFIED** (`ha01_p6_state_store_ryw_and_stale_p4_exhaustive`, exhaustive 72-tuple Cartesian product) |
| **P07** | `C01`, `C02`, `C06` | `LeaseManager` strict priority lattice (`Safety > HardwareKey > User > Auto > Plugin`), session anti-resurrection, expired lease `renew()` rejected | `lease.rs:34-445`, `lease_ops.rs:38-121` | **VERIFIED** (`ha01_p7_lease_priority_lattice_anti_resurrection_and_expired_renew`) |
| **P08** | `C06` | `IdempotencyCache` FIFO boundedness (64/principal, 512 global), digest conflict detection, bounded waiter timeout (`MAX_ACTION_DEADLINE_MS`) | `idempotency.rs:10-275`, `executor.rs:541-599` | **VERIFIED** (`executor_eventbus_and_controllers.rs` + `executor.rs:541-599`) |
| **P09** | `C04`, `C05` | `ProfileTxEngine` never performs blind rollback on `OutcomeUnknown`; reverse-order compensation on confirmed failure; stale generation short-circuit | `tx.rs:110-590` | **VERIFIED** (`tx_fault_matrix_and_journal.rs` + `ha05_m04`) |
| **P10** | `C05` | `TxJournal` append+`fsync` precedes hardware write; torn-tail recovery uses `set_len` (no `O_TRUNC`); schema downgrade fails closed | `journal.rs:215-405` | **VERIFIED** (`tx_fault_matrix_and_journal.rs`) |
| **P11** | `C03`, `C04` | P0 `LifecycleCoordinator::shutdown` executes M16 triad (`set_pwup(false, 0) -> set_mode_enable(false) -> set_fans_auto()`) within bounded latency | `lifecycle.rs:298-495` | **VERIFIED** (`ha01_p3_p4_p11_p12`, `p0_barrier_and_lifecycle.rs`) |
| **P12** | `C02` | P0 arbiter queue is strictly bounded (`ArbiterLimits::p0_limit`, default `64`) and rejects overflow with `QueueFull` rather than OOMing | `arbiter_queue.rs:97-115`, `arbiter.rs:622-665` | **VERIFIED** (`ha01_p3_p4_p11_p12_lifecycle_m16_order_and_bounded_p0_lane`) |

### 2.3 Defect Closed During HA-01
- **`HA-01-P1` (FIXED at `2647286`):** `TxJournal::replay_and_recover_with_unresolved_locked` (`crates/ucc-daemon-core/src/journal.rs:410-430`) previously overwrote `*st = entry.state` without checking `WriteState` ordering. Fixed by enforcing transitive DAG reachability (`write_state_reachable`) on replay, failing closed with `io::ErrorKind::InvalidData` on any backwards or cross-branch state regression.

---

## 3. HA-02 — Exhaustive Failure Analysis (FMEA/FMECA & FTA)

Analyzed **15 single and combined failure modes** across Agent 1's 5 crates.

| Mode ID | Failure Mode (Single / Combined) | Effect without Mitigation | Detection & Mitigation in Code | Status at `2647286` |
| :--- | :--- | :--- | :--- | :--- |
| **FM-01** | EC worker thread hangs/wedges during P2 write | P0 safety handoff blocked | `LifecycleCoordinator` P0 timeout (`<= 250 ms`) poisons EC domain & fences ownership (`arbiter.rs:749-750`) | **MITIGATED & TESTED** |
| **FM-02** | Non-EC worker (NVML/BLE/HID) wedges during shutdown | Daemon fails to release EC / fans | Independent 6-domain workers; EC P0 triad completes in `< 1 ms`, workers joined within `<= 200 ms` budget | **MITIGATED & TESTED** |
| **FM-03** | Thermal sensor reads `NaN`/`0`/`>150°C` or stalls `> 3s` | Fan stops or runs at low duty while overheating | `FanController::tick_cancellable` fails closed to `set_fans_auto()`; `TelemetryStore` 3s watchdog latches `SensorInvalid` (`telemetry.rs:310-335`); `CoolerController` latches `overheat_override` (`cooler.rs:1100`) | **MITIGATED IN CORE** (Wiring in `uccd`: see Handoff Agent 2 `HA09-2`) |
| **FM-04** | Sudden thermal spike (`50°C -> 90°C`) on `0%` fan curve | EWMA lag permits `0%` fan duty for 2+ ticks | **FIXED (`HA09-1`)** at `2647286`: `CRITICAL_TEMPERATURE_C = 80` (`SAFE-HW-003`) and `manage_critical_temperature(raw_temp.max(effective_temp), speed)` in `ucc-core/src/cooling.rs` | **FIXED & TESTED** (`ha09_1`) |
| **FM-05** | `TempProfile` lease expires during blocking hardware I/O + I/O fails | Rollback resurrects expired lease via stale pre-I/O `now_ns` | **FIXED (`HA-02-P2-01`)** at `2647286`: re-samples `self.clock.awake_now().as_nanos()` post-I/O before commit/rollback in `executor_dispatch.rs` | **FIXED & TESTED** (`ha02_combined_fault_lease_expiry_during_hw_io_does_not_resurrect`) |
| **FM-06** | Duplicate `idempotency_key` arrives with `deadline_ms: None` while first call hangs | Waiter blocks indefinitely on `idempotency_cv` | **FIXED (`HA-07`)** at `2647286`: bounded `wait_timeout(..., MAX_ACTION_DEADLINE_MS)` in `executor.rs:541-599` returning retryable `DeadlineExceeded` | **FIXED** |
| **FM-07** | `TxJournal` ENOSPC / power loss mid-append (torn tail) | Corrupt journal blocks restart or loses tx | `append_durable_batch` truncates via `set_len` on error; replay truncates torn EOF line without `O_TRUNC` (`journal.rs:343-399`) | **MITIGATED & TESTED** |
| **FM-08** | Corrupted journal reorders records backwards (valid checksum) | State regresses (`ConfirmedApplied -> Dispatched`) | **FIXED (`HA-01-P1`)** at `2647286`: transitive `WriteState` DAG validation rejects illegal regressions (`journal.rs:410-430`) | **FIXED & TESTED** (`ha01_p5`) |
| **FM-09** | `ProfileTxEngine` step returns `OutcomeUnknown` (timeout/I/O ambiguity) | Blind rollback corrupts unknown hardware state | Engine marks `OutcomeUnknown`, forbids `RolledBack`, sets `unknown_outcome_epoch` (`tx.rs:244-590`, `state.rs:656`) | **MITIGATED & TESTED** |
| **FM-10** | NTP / RTC wall-clock jump during fan write-failsafe backoff | Backoff sleeps for hours or never retries | **FIXED (`HA-02-P3-01`)** at `2647286`: `fan_controller.rs::current_epoch_ms` migrated from `SystemTime::now()` to `RealClock::monotonic_now()` | **FIXED** |
| **FM-11** | `FanWorkerHandle` dropped on Tokio async thread without `shutdown()` | Blocks Tokio async worker on `io_lock.lock()` or blocking `set_fans_auto()` I/O | **FIXED (`HA-03-P2`)**: unconditionally offloads `io_lock.lock()` + `set_fans_auto()` via `handle.spawn_blocking(...)` (with OS fallback thread `ucc-fan-drop-auto`) whenever `Handle::try_current().is_ok()` | **FIXED** |
| **FM-12** | Disconnected client session races with late `AcquireLease` | Zombie lease resurrected after disconnect | `LeaseManager` tombstones revoked sessions (`MAX_REVOKED_SESSIONS = 4096` LRU) and rejects `SessionBound` re-acquire | **MITIGATED & TESTED** (`ha01_p7`) |
| **FM-13** | Pump `V12` command injected via legacy DTO, JSON profile, or raw BLE packet | Physical pump hardware damage | Defense-in-depth ban at 6 layers (`ucc-contracts`, `ucc-core`, `ucc-daemon-core`, `cooler.rs`, `bluez_cooler.rs`, `winrt_cooler.rs`) | **MITIGATED & TESTED** |
| **FM-14** | NVML query while NVIDIA dGPU is in D3cold | Unwanted dGPU wakeup / power drain | `NvidiaPowerGuard` checks sysfs `runtime_status` before every NVML call (`nvml.rs:1204-1215`); bounded init retry (`MAX_INIT_ATTEMPTS = 4`) | **MITIGATED & TESTED** |
| **FM-15** | `SIGKILL` / daemon crash while manual fan mode armed | Fans stuck at low manual duty | Linux kernel `uwcc-rs` deadman (`5–30 s` timeout + fd-close auto-restore); Windows manual fan disabled fail-closed until KMDF driver | **MITIGATED** (Windows WMI `0x0751` caveat: see Section 10 & Handoff) |

**FTA Top-Event Summary (`TE-1: Sustained Uncooled Overheat`, `TE-2: Hardware Damage via V12/EC Miswrite`):**
- `TE-1` is guarded by three software/kernel layers (`FanControlLogic` raw/filtered `>= 80°C`, `FanController` fail-closed auto restore, and `uwcc-rs` kernel deadman), **subject to Common-Cause Failures (CCF)** analyzed in `HIGH_ASSURANCE_CORE_PROOF_REPORT.md` §8 (stuck-at-valid sensor, EC firmware lockup, and Agent 2 legacy paths).
- `TE-2` (`V12` pump voltage) has **zero** single-component bypass paths across all 6 validation/transport layers.

---

## 4. HA-03 — Concurrency Engineering (Lock Hierarchy DAG & Happens-Before Map)

### 4.1 Global Lock Hierarchy DAG (Verified Cycle-Free)
Across all 5 Agent 1 crates, all mutexes/rwlocks form a **strict cycle-free Directed Acyclic Graph (DAG)** with **zero nested lock cycles**:

```text
Level 0 (Ingress Serialization — sibling locks, never nested):
  ├── ActionExecutor::idempotency (paired with idempotency_cv; acquired strictly before/after dispatch_lock)
  └── ActionExecutor::dispatch_lock
        ├──> Level 1 (State / Lease / Capability):
        │      ├── StateStore::writer_lock (ArcSwap readers are lock-free)
        │      │     └──> LeaseManager::state (strict one-way edge in set_base_profile_id_locked; never reversed)
        │      └── CapabilityRegistry::writer_lock (ArcSwap readers are lock-free)
        └──> Level 2 (Hardware Execution):
               └── HardwareArbiter::executors[i].queue (`Arc<(Mutex<DomainQueue>, Condvar)>`; NEVER held across task `op()` execution!)
                     └── Level 3 (Backend Transport Locks — acquired only inside worker `op()`):
                           ├── UwccBackend::manual_fan_targets -> RamFanController::state -> UwccBackend::ec_rmw_lock -> UwccBackend::deadman_lease
                           ├── TuxedoIoBackend::clevo_fan_lock
                           ├── FanWorkerHandle::io_lock (independent of FanWorkerHandle::shared)
                           ├── NvmlWrapper::session_lock (RwLock)
                           ├── HandleSlotCache::slots -> HandleSlotCache::slot[key] (slots released before acquiring slot[key])
                           └── Win32WmiEcTransport::worker
```

- **Reentrant Arbiter Guard:** `HardwareArbiter` uses thread-local `CURRENT_WORKER_DOMAIN` to reject any worker-to-arbiter reentrant call with `ArbiterError::ReentrantCall`, making cross-domain worker deadlock structurally impossible.
- **Condvar Wakeup Hygiene:** All 7 `Condvar` primitives across 4 defining files (`arbiter.rs`, `executor.rs`, `lifecycle.rs`, `fan_controller.rs`) mutate the predicate under the paired `Mutex` before calling `notify_one`/`notify_all` — no lost wakeups observed in bounded explicit-state model (`InvNoLostWakeup`, 5,223 states) or static review (`Loom` `BLOCKED`).
- **Atomic Happens-Before & ABA Freedom:**
  - `FenceState::epoch` (`AtomicU64`, `AcqRel`/`Acquire`): strictly monotonic 64-bit counter (no ABA for >584 years at 1 GHz).
  - `FenceState::p0_latch` (`AtomicBool`, `Release`/`Acquire`) and `p0_pending[6]` (`AtomicUsize`, `AcqRel`/`Acquire`): paired with `DomainExecutor::queue` mutex so P0 visibility precedes worker dequeue.
  - `StateStore` (`ArcSwap<StateSnapshot>`): copy-on-write publication under `writer_lock` guarantees lock-free linearizable reads.
- **Defect Closed (`HA-03-P2`, `2647286`):** `FanWorkerHandle::drop` no longer blocks Tokio async worker threads when dropped without awaiting `shutdown()`.

---

## 5. HA-04 — Memory Safety & FFI Audit

### 5.1 Zero-`unsafe` Core Crates
- `crates/ucc-contracts/src/`: `#![forbid(unsafe_code)]` — **0 `unsafe` blocks**
- `crates/ucc-core/src/`: `#![forbid(unsafe_code)]` — **0 `unsafe` blocks**
- `crates/ucc-daemon-core/src/`: `#![forbid(unsafe_code)]` — **0 `unsafe` blocks**

### 5.2 FFI & `unsafe` Registry (`ucc-hardware` & `ucc-lighting`)

| Crate / File | FFI Surface | ABI / Safety Verification | Fixes Applied (`2647286`) |
| :--- | :--- | :--- | :--- |
| `ucc-hardware/src/sysfs.rs` | `libc::opendir`, `readdir`, `closedir`, `openat` (`O_NOFOLLOW`) | Validated RAII `DirGuard` & fd containment | **FIXED `HA-04-01` (P2 Rust UB):** replaced `(*ent).d_name.as_ptr()` with `std::ptr::addr_of!((*ent).d_name).cast::<libc::c_char>()` |
| `ucc-hardware/src/winrt_cooler.rs` | `combase.dll` (`RoInitialize`, `RoGetActivationFactory`, `IUnknown::Release`) | COM vtable slot 2 verified | **FIXED `HA04-01` (P2 Safety Contract):** marked `ComUnknownGuard::from_raw` as `unsafe fn` with `# Safety` contract + caller `// SAFETY:` |
| `ucc-hardware/src/uwcc/uapi.rs` | `/dev/uwcc` 8 `#[repr(C)]` structs, 9 ioctls | 100% byte-for-byte match vs `kernel/uwcc-rs/include/uapi/uwcc.h` | Bounded `EINTR` via `ioctl.rs::retry_eintr` (`MAX_EINTR_RETRIES = 16`) |
| `ucc-hardware/src/drm_kms.rs` | Linux DRM KMS ioctls (`5` `#[repr(C)]` structs) | Compile-time `size_of` asserts present (`64, 68, 80, 20, 104`) | Bounded `EINTR` (`MAX_EINTR_RETRIES = 16`) |
| `ucc-hardware/src/nvml.rs` | `libnvidia-ml.so` / `nvapi64.dll` via `libloading` | D3cold guard before every FFI call | Added compile-time `size_of`/`align_of` asserts on `NvmlUtilization` + bounded init loop (`4`) |
| `ucc-hardware/src/efi_mux.rs` | `FS_IOC_{GET,SET}FLAGS` ioctls | RAII `ImmutableFlagGuard` restores flags | Bounded `EINTR` (`MAX_EINTR_RETRIES = 16`) |
| `ucc-hardware/src/windows_wmi.rs` | Win32 COM/WMI `IWbemServices` vtables | Vtable offsets verified ABI-exact | Bounded `sync_channel(1)` + `5 s` `recv_timeout` + detach on timeout |
| `ucc-hardware/src/windows_display.rs` | `EnumDisplaySettingsExW`, `ChangeDisplaySettingsExW`, DXVA2 | `DevModeW` zero-init + `dm_size` set | Bounded `MAX_DISPLAY_MODES = 512` + `// SAFETY:` |
| `ucc-lighting/src/hidraw_linux.rs` | Linux `hidraw` `HIDIOC{G,S}FEATURE` | `O_NOFOLLOW \| O_CLOEXEC`, `MAX_IOCTL_EINTR_RETRIES = 8` | Verified clean |
| `ucc-lighting/src/windows_hid.rs` | Win32 `SetupDi*` & `HidD_*` | RAII `DeviceInfoSetGuard` & `WinHandle` | Bounded `MAX_HID_DEVICES = 512` |

- **Sanitizers & Miri (`ASan`, `TSan`, `MSan`, `Miri`):** **BLOCKED** locally (stable `rustc 1.99.1` only; no nightly/miri/sanitizer runtimes installed in offline VM). Logged in **Section 14 (Handoff to Agent 4)**.

---

## 6. HA-05 — Semantic Mutation Testing Results (`2647286`)

- **Tooling Note:** `cargo-mutants` binary is **BLOCKED** in this offline VM (logged for Agent 4 CI). Instead, an automated Python semantic mutation harness executed **24 concrete single-line semantic mutations** spanning **all 12 mandatory HA-05 classes** violating `C01–C13`, restoring each file cleanly after every test run.
- **Measured Kill Rate on Tested Applicable Semantic Mutations:** **22 / 22 KILLED** in Wave HA + **7 / 7 additional non-equivalent mutations KILLED** in Wave HA+ = **29 / 29 KILLED** within the declared manual corpus (`M02` and single-site `M34` documented as equivalent; `M16` `fsync` strictly **`UNVERIFIED`**; full `cargo-mutants` **`BLOCKED`** locally).
- **Concurrent-Window / Host-Unobservable Mutants (Documented Separately, 2):**
  - `M02` (`arbiter.rs:549` `p0_latch` check): **CONCURRENT-WINDOW DEFENSE-IN-DEPTH (NOT EQUIVALENT UNDER INTERLEAVING)** — in single-threaded / coarse-grained TLA+ transitions it is shadowed by `arbiter.rs:543`, but in concurrent Rust execution `p0_latch` (`arbiter.rs:415,438`) is stored in a separate atomic before `ownership_epoch` (`arbiter.rs:426,441`), so line `549` actively closes that transient `(Claimed, p0_latch = true)` fail-closed window.
  - `M16` (`journal.rs:239` `file.sync_all()`): **UNOBSERVABLE WITHOUT POWER-LOSS INJECTION** — Linux tmpfs/ext4 page cache exposes buffered `write_all` bytes to subsequent opens even without `fsync`. Logged in Handoff to Agent 4 for `dm-flakey` / `strace` verification in CI.

| ID | Mutation Class | Target (`file:line`) | Violated Contract | Killing Test (`2647286`) | Result |
| :--- | :--- | :--- | :---: | :--- | :---: |
| **M01** | 1. Priority inversion | `arbiter_queue.rs:270` | `C02`, `C03` | `ha_formal_model_check::ha01_p1_p2_fencing_epoch_monotonicity_and_p0_preemption` | **KILLED** |
| **M03** | 2. Epoch check removal | `arbiter.rs:125` | `C01` | `ha_formal_model_check::ha01_p1_p2_fencing_epoch_monotonicity_and_p0_preemption` | **KILLED** |
| **M04** | 2. Profile gen check removal | `tx.rs:111` | `C01`, `C04` | `ha_mcdc_and_faults::ha05_m04_stale_software_only_tx_short_circuits_before_persist` | **KILLED** |
| **M05** | 3. Privilege check skip | `executor.rs:480` | `C06`, `C07` | `hardware_port_dispatch::issue_34_and_35_bound_hardware_port_confirms_applied_and_propagates_failures` | **KILLED** |
| **M06** | 3. Privilege downgrade | `ucc-contracts/src/action.rs:386` | `C06`, `C07` | `hardware_port_dispatch::issue_34_and_35_bound_hardware_port_confirms_applied_and_propagates_failures` | **KILLED** |
| **M07** | 4. Tx rollback removal | `tx.rs:577` | `C04`, `C05` | `tx_fault_matrix_and_journal::faulty_tx_step_matrix_timeout_no_blind_rollback_and_superseded` | **KILLED** |
| **M08** | 4. CPU rollback removal | `ucc-hardware/src/cpu/worker.rs:253` | `C04` | `cpu_topology_and_control::round6_apply_cpu_profile_rolls_back_max_freq_and_online_cores_on_epp_error` | **KILLED** |
| **M09** | 5. Hardware readback ignore | `tx.rs:244` | `C04` | `tx_fault_matrix_and_journal::faulty_tx_step_matrix_timeout_no_blind_rollback_and_superseded` | **KILLED** |
| **M10** | 5. Stale P4 guard bypass | `state.rs:753` | `C05` | `p0_barrier_and_lifecycle::state_store_ryw_cas_same_tick_stale_p4_and_monotonic_freshness` | **KILLED** |
| **M11** | 6. Validation weakening | `ucc-core/src/charging.rs:149` | `C06`, `C10` | `domain_validation::test_charging_policy_thresholds` | **KILLED** |
| **M12** | 6. Sysfs traversal bypass | `ucc-hardware/src/sysfs.rs:270` | `C07` | `sysfs_failure_matrix::test_matrix_path_traversal_prevention` | **KILLED** |
| **M13** | 7. Deadman flag skip | `ucc-hardware/src/uwcc/mod.rs:671` | `C03` | `deadman_and_cloexec::deadman_uapi_upgrade_compatibility_matrix` | **KILLED** |
| **M14** | 7. Deadman UAPI guard skip | `ucc-hardware/src/uwcc/uapi.rs:370` | `C03` | `deadman_and_cloexec::deadman_fails_closed_without_capability_flag_or_on_enotty` | **KILLED** |
| **M15** | 8. Journal commit order violation | `tx.rs:192` | `C05` | `tx_fault_matrix_and_journal::tx_journal_enospc_torn_tail_downgrade_fail_closed_and_tx_id_resume` | **KILLED** |
| **M17** | 9. Idempotency lookup bypass | `idempotency.rs:53` | `C06`, `C04` | `executor_eventbus_and_controllers::action_executor_ingress_fifo_idempotency_read_only_cas_and_event_bus` | **KILLED** |
| **M18** | 9. Digest conflict bypass | `executor.rs:547` | `C06` | `executor_eventbus_and_controllers::action_executor_ingress_fifo_idempotency_read_only_cas_and_event_bus` | **KILLED** |
| **M19** | 10. Expired lease accept | `lease_ops.rs:47` | `C01`, `C02`, `C06` | `ha_formal_model_check::ha01_p7_lease_priority_lattice_anti_resurrection_and_expired_renew` | **KILLED** |
| **M20** | 10. Renew expired lease | `lease.rs:386` | `C02`, `C06` | `ha_formal_model_check::ha01_p7_lease_priority_lattice_anti_resurrection_and_expired_renew` | **KILLED** |
| **M21** | 11. Cooling op result sub | `controllers.rs:290` | `C04`, `C11` | `executor_eventbus_and_controllers::six_controllers_watchdog_recovery_safety_plane_and_strict_bounds` | **KILLED** |
| **M22** | 11. Charge op result sub | `controllers.rs:665` | `C04`, `C11` | `ha_mcdc_and_faults::ha05_m22_charge_thresholds_hw_failure_propagates_and_marks_failed` | **KILLED** |
| **M23** | 12. V12 pump ban bypass | `ucc-hardware/src/cooler.rs:147` | `C03`, `C10` | `cooler_protocol::test_packet_encoder_pump_voltage` | **KILLED** |
| **M24** | 12. Sensor watchdog bypass | `telemetry.rs:310` | `C03`, `C11` | `ha_mcdc_and_faults::ha06_mcdc_d6_d7_d8_thermal_plausibility_recovery_and_watchdog` | **KILLED** |

---

## 7. HA-06 — Structural Coverage & MC/DC Analysis

- **Automated Line/Branch/MC/DC Instrumentation (`cargo-llvm-cov`, `rustc -C instrument-coverage=mcdc`):** **BLOCKED** in this offline stable-only VM (`llvm-cov` and `cargo-llvm-cov` absent). Logged in **Section 14 (Handoff to Agent 4)**.
- **Manual Structural MC/DC Audit & Test Closure:** Inventoried **22 safety-critical compound boolean decisions (D1–D22)** across pump V12 rejection, overheat hysteresis, thermal sensor plausibility/watchdog/recovery, P0 fencing & poison latching, privilege elevation & lease authorization, journal durability/recovery, sysfs containment, and NVML D3cold guard.
- **High-Priority MC/DC Gaps Closed at `2647286` (`crates/ucc-daemon-core/tests/ha_mcdc_and_faults.rs`):**
  - **D6** (`is_valid_temperature_c`): `NaN`, `+inf`, `0.99`, `1.0`, `150.0`, `150.1`
  - **D7** (`SensorInvalid` recovery): `max_valid_temp == 80.0` stays `SensorInvalid`; omitted previously-seen GPU `>= 80°C` blocks recovery; fresh CPU+GPU `< 80°C` clears `SensorInvalid`
  - **D8** (`evaluate_sensor_watchdog_with`): exact `3_000_000_000 ns` boundary (no trip), `3_000_000_001 ns` (single trip), repeated call while `SensorInvalid` (no double escalation), `Emergency` state preserved (never downgraded)
  - **D11** (timeout poison latching): `(T, F, F)` started non-EC task timeout poisons domain
  - **D13 & D14** (`required_privilege`): `ctgpOffset` & `nvidiaCTGPOffset` aliases; `AcquireLease(TempProfile)` extra-key smuggling; non-bool `enableWaterCooler` & `manualFanSpeed == 0`
  - **D16** (`LeaseManager` core spoofing & release auth): all 4 `is_core` vectors (`(T,T,T)`, `(F,T,T)`, `(T,F,T)`, `(T,T,F)`) isolated via core-only quota; `Zone1Core` vs non-core admin vs non-owner release matrix
- **Structural Dead-Condition Note (D15b):** `ActionPayload::is_read_only_preview_exempt()` (`ucc-contracts/src/action.rs:419-421`) is `pub const fn -> false`, making the `!is_read_only_preview_exempt()` arm in `executor.rs:499-500` identically `true` in v1.2.0 (intentional placeholder for future read-only exempt commands).

---

## 8. HA-07 — Resource Determinism & Bounds Registry

Every queue, cache, buffer, thread pool, file descriptor pool, retry loop, and timeout across Agent 1's 5 crates was audited. All **5 P2** and **5 P3** unbounded/infinite-wait findings in Agent 1's crates were **FIXED at `2647286`**:

| Resource | Location | Hard Bound (`2647286`) | Overload / Failure Behavior |
| :--- | :--- | :--- | :--- |
| **Arbiter `P0` queue** (per domain × 6) | `arbiter_queue.rs:97-115`, `arbiter.rs:622-665` | `p0_limit = 64` (**FIXED P2**) | Returns `ArbiterError::QueueFull` after pruning aborted tasks |
| **Arbiter `P1–P4` queues** (per domain × 6) | `arbiter_queue.rs:104-112` | `P1: 8`, `P2: 32`, `P3: 8`, `P4: 4` (max 312 global) | `P1`/`P4`: `QueueFull`; `P2`: coalesce; `P3`: evict oldest |
| **Idempotency waiter** (`deadline_ms: None`) | `executor.rs:541-599` | `MAX_ACTION_DEADLINE_MS` (`30 s`) (**FIXED P2**) | Returns retryable `ActionErrorCode::DeadlineExceeded` |
| **Idempotency cache** | `idempotency.rs:10-12` | `64` / principal, `512` global | FIFO eviction of completed; `QueueFull` if all `InFlight` |
| **EventBus channels** | `event_bus.rs:59-62` | `State: 256`, `Edge: 64`, `Stream: 1`, `Safety: 1` | Lag drop / `EdgeEmitError::Full` / monotonic overwrite |
| **Lease quotas & tombstones** | `lease_types.rs:50-58`, `lease.rs:17` | `64` non-core, `8`/principal, `8` core reserved, `4096` revoked sessions | `QuotaExceeded` / LRU tombstone eviction |
| **ActionRequest JSON & TxJournal** | `action.rs:13-28`, `journal.rs:22,298` | `256 KiB` / depth `16`; Journal `4 MiB` (`Read::take(4 MiB + 1)` **FIXED P3 TOCTOU**) | Pre-auth `ValidationError` / `InvalidData` fail-closed |
| **Sysfs read & Process output** | `sysfs.rs:359`, `traits.rs:709` | `64 KiB` sysfs read; `64 KiB` stdout + `64 KiB` stderr | Bounded `take()` / excess drained without allocation |
| **EINTR syscall retry loops** | `ioctl.rs:216`, `drm_kms.rs:248`, `efi_mux.rs:141` | `MAX_EINTR_RETRIES = 16` (**FIXED P2**) | Returns `EINTR` error once exhausted |
| **Win32 display & HID enumeration** | `windows_display.rs:663`, `windows_hid.rs:940` | `MAX_DISPLAY_MODES = 512`, `MAX_HID_DEVICES = 512` (**FIXED P2**) | Bounded `while idx < MAX_*` loop |
| **Windows WMI worker channel** | `windows_wmi.rs:2205-2285` | `sync_channel(1)`, `recv_timeout(5 s)`, detach on timeout (**FIXED P2**) | Returns `PlatformError::Unavailable`, never hangs `Drop` |
| **NVML init retry / CPU warn sets / Lid callbacks** | `nvml.rs:1192`, `cpu/worker.rs:215`, `windows_lid.rs:350` | `MAX_INIT_ATTEMPTS = 4`, `64` warned tokens, `MAX_LID_CALLBACKS = 64` (**FIXED P3**) | Fails closed / skips excess insertions |
| **HID open handle cache** | `ucc-lighting/src/handle_cache.rs:79-94` | Hard cap `MAX_OPEN_HANDLES = 16` (**FIXED P3**) | Returns `LightingError::Unavailable` when all 16 slots active |
| **Worker threads** | `arbiter.rs:206`, `fan_controller.rs:561` | Fixed `6` arbiter OS threads + `1` fan blocking task | Joined within `<= 200 ms` shutdown budget |

---

## 9. HA-08 — Performance Engineering & Reproducible Benchmarks

- **Methodology:** Executed release-optimized (`--release`) qualified benchmark suite `crates/ucc-daemon-core/tests/ha_perf_bench.rs` at commit `ab016ef` on `Linux 6.12.105+ x86_64` (`Intel Xeon Platinum 8481C`, 2 vCPU, `rustc 1.99.1`), with warm-up, 5 independent runs, 95% Student-$t$ CI, nearest-rank ceil tails, and untimed setup for `lifecycle_safe_state_shutdown` (full methodology in `HIGH_ASSURANCE_CORE_PROOF_REPORT.md` §9).
- **Reproduction Command:**
  ```bash
  cargo test --release -p ucc-daemon-core --test ha_perf_bench -- --ignored --nocapture
  ```
- **Measured Results (`ab016ef` — all rows from single qualified run):**

| Benchmark | Runs × N | P50 Mean ± 95% CI | Worst P95 | Worst P99 | Worst P99.9 | Max | Scope / Note |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `state_store_load` (lock-free `ArcSwap`) | 5 × 5,000 | **43.0 ± 0.0 ns** | 44 ns | 45 ns | 55 ns | 17.87 µs | `SOFTWARE_ONLY` |
| `state_store_commit_transition` | 5 × 2,000 | **359.4 ± 0.7 ns** | 374 ns | 384 ns | 411 ns | 20.83 µs | `SOFTWARE_ONLY` |
| `arbiter_execute_sync_p2` (thread hop) | 5 × 500 | **16.29 ± 0.11 µs** | 19.10 µs | 24.43 µs | 274.9 µs | 274.9 µs | `SOFTWARE_ONLY` |
| `arbiter_execute_sync_p0` (thread hop) | 5 × 500 | **13.79 ± 7.70 µs** | 18.61 µs | 23.42 µs | 170.4 µs | 170.4 µs | `SOFTWARE_ONLY` |
| `lease_acquire_resolve_release` | 5 × 1,000 | **502.0 ± 9.1 ns** | 560 ns | 587 ns | 7.46 µs | 20.39 µs | `SOFTWARE_ONLY` |
| `action_executor_idempotency_hit` (verified `Applied`) | 5 × 1,000 | **1.41 ± 0.02 µs** | 2.45 µs | 2.50 µs | 9.05 µs | 12.66 µs | `SOFTWARE_ONLY` |
| `tx_journal_append_batch_fsync` (real `fsync`) | 5 × 40 | **1.55 ± 0.08 ms** | 2.36 ms | 3.22 ms | 3.22 ms | 3.22 ms | `OS_FSYNC` |
| `lifecycle_safe_state_shutdown` (`NoopP0Port`, isolated) | 5 × 10 | **176.8 ± 18.4 µs** | 742.9 µs | 742.9 µs | 742.9 µs | 742.9 µs | `SOFTWARE_ONLY_NOOP_PORT` (NOT EC latency / NOT WCET) |
| `arbiter_p2_4threads` (4-thread barrier contention) | 5 × 2,000 | **18.52 ± 4.30 µs** | 38.73 µs | 54.66 µs | 259.2 µs | 389.1 µs | `SOFTWARE_ONLY_CONTENDED` |

- **Memory Footprint (`VmRSS`):** `2,916 KiB` start -> `3,620 KiB` end in `ha_perf_bench`; **0 KiB steady-state drift** (`3,708 KiB` flatline across `T2..T10`, `Threads: 2 -> 2`) in the 200k-op / 120-thread Wave HA+ soak test (`HIGH_ASSURANCE_CORE_PROOF_REPORT.md` §7.2).

---

## 10. HA-09 — Hardware Safety End-to-End Chain

| Safety Chain | End-to-End Verdict (Agent 1 Scope) | Residual / Cross-Agent Notes |
| :--- | :---: | :--- |
| **1. Fan Control & `SAFE-HW-003`** | **PASS** (`CRITICAL_TEMPERATURE_C = 80`, raw spike `raw_temp.max(effective_temp)` fixed at `2647286`) | `FanController` fails closed to `set_fans_auto()` on sensor loss/write error; kernel deadman covers crash. |
| **2. Pump `V12` Hardware-Damage Ban** | **PASS (0 bypasses)** | Enforced at all 6 layers (`ucc-contracts`, `ucc-core`, `ucc-daemon-core`, `cooler.rs`, `bluez_cooler.rs`, `winrt_cooler.rs`). |
| **3. CPU/GPU Power Limits & `PL4D`** | **PASS** in Agent 1 crates | `PL4D` (`0x0727 BIT(7)`) preserved; `profile_tx` transactional rollback. Legacy D-Bus/sysfs `-1000..=1000 W` drift logged in Handoff Agent 2 (`HA09-5`). |
| **4. Charging Thresholds (`20..=95`/`20..=100`)** | **PASS** in `ucc-contracts` & EC backends (`0x07B9 == 0 -> 100%`, `BIT(7)` clear, ordered writes + rollback) | Legacy D-Bus & `ucc-config` bounds (`0..100`) & unwired `PlatformBackend::set_charge_thresholds` in `uccd` logged in Handoff Agent 2 (`HA09-4`). |
| **5. Thermal Protection (`90°C`/`80°C` & 3s Watchdog)** | **PASS** in `ucc-daemon-core` & `ucc-hardware` | `TelemetryStore` 3s watchdog & `ThermalSafetyState` unwired in `uccd` — logged as **P1 Handoff to Agent 2 (`HA09-2`)**. |
| **6. EC Register Access & Kernel Deadman (`C03`)** | **PASS** on Linux (`O_NOFOLLOW \| O_NONBLOCK \| O_CLOEXEC`, `UWCC_FLAG_HAS_DEADMAN_TOKEN`, M13 fail-closed verified) | Windows preview WMI `0x0751` `latch_ufme` in `set_tdp`/`set_perf_profile` on `0x1A` chassis (`HA09-3`) tracked for Windows GA KMDF deadman milestone. |
| **7. NVML D3cold Guard & HID Lighting (`048D:7001`/`7000`)** | **PASS (0 bypasses)** | `NvidiaPowerGuard` fails closed on D3cold; `UniwillHidTransport` excludes `0xFF89` and requires explicit interface metadata. |

---

## 11. HA-10 — Architectural Stability & v1.3.0–v2.0.0 Readiness

No speculative abstractions were added in v1.2.0. Four concrete future-milestone blockers are documented for scheduled roadmap work:

1. **Plugin Runtime (v1.3.0 / M17):** `ActionPayload::action_id_str(&self) -> &'static str` will need `&str`/`Cow<'_, str>` before freezing M17 SDK; `Zone2Extension` currently maps to `LeasePriority::Auto` (leaving `Plugin` unreachable); `CapabilityRegistry` needs `remove`/`revoke` + owner provenance for plugin unload/quarantine.
2. **Windows GA (v1.4–v1.5 / `ADR-06`):** `journal_guard.rs` (`crates/ucc-daemon-core/src/journal_guard.rs:58-97`) now provides a `#[cfg(windows)]` `dir.sync_all()` implementation that treats `ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED` as best-effort / filesystem-dependent (not a pure no-op; still pending native Windows volume-flush verification for `C05`); `CallerPrincipal` lacks structured Windows `logon_session_id`/`integrity_level` (`C06`); `ucc-core::clock` needs native Windows boot-epoch UUID; `HardwareHealth` should converge with `ucc_core::execution::HealthState::Unsupported`.
3. **Slint GUI (v1.3–v2.0 / `ADR-14`):** Wire enums (`SystemEvent`, `ActionOutcome`, `CapabilityAvailability`, `LeaseResource`) lack `#[serde(other)]` / `#[non_exhaustive]`; add versioned `GetStateSnapshotResponseDto` and monotonic `event_seq` on `EventBus` for `C06` `ResyncRequired` recovery.
4. **Device Broker (v1.4 / M18) & Automation Engine (v1.5 / M19):** `HardwareArbiter` is fixed at `[DomainExecutor; 6]` and `DomainMask(u8)`; `ActionExecutor::dispatch_lock` serializes all domains across I/O (`C02`); `IdempotencyCache` needs durable pinning of `OutcomeUnknown` against FIFO eviction (`C06`) and `BootTimestamp` lease expiry.

---

## 12. HA-11 — Known Regressions Closure

All HA-11 baseline regressions were verified fixed and covered by automated tests:
1. **`CLOCK_HYGIENE` in `crates/ucc-hardware/src/traits.rs` (`be00e59`):** Replaced all 6 `Instant::now()` calls in `RealProcessRunner` (Unix + non-Unix) with `RealClock::monotonic_now()`. `xtask arch-check` passes with `0` violations across 117 files.
2. **Fractional `tablePump` Temperatures (`be00e59`):** Added `deserialize_rounded_temp` (`f64::round()` half-away-from-zero, rejecting non-finite/out-of-range/non-numeric) to `PumpPoint::temp` (`ucc-core/src/fan.rs`) and `LegacyFanPointDto::temp` (`ucc-core/src/dto.rs`) + regression test `ha11_table_pump_accepts_finite_fractional_temperatures_and_rejects_non_numeric`.
3. **Experimental Hotkey `"firmware"` Validation (`be00e59`):** Synchronized `regression_experimental_hotkey_actions_serde_and_validation` with `f6f4616b` (`"firmware"` restricted to `"mode_button"`).

---

## 13. Residual Risks & Tooling Limitations

| Item | Classification | Reason / Mitigation |
| :--- | :---: | :--- |
| `TLA+/TLC` & `cargo-kani` formal proofs | **BLOCKED** | Not installed in offline VM; replaced locally by deterministic Rust production-code model checker (`ha_formal_model_check.rs`). Requested in CI Handoff to Agent 4. |
| `Miri`, `TSan`, `ASan`, `MSan` | **BLOCKED** | Stable-only toolchain (`rustc 1.99.1`), no nightly/sanitizer runtimes offline. Requested in CI Handoff to Agent 4. |
| `cargo-llvm-cov` / `rustc -C instrument-coverage=mcdc` | **BLOCKED** | `llvm-cov` / `llvm-profdata` absent in VM; manual MC/DC matrix + targeted tests completed locally. Requested in CI Handoff to Agent 4. |
| `cargo-mutants` full workspace run | **BLOCKED** | Binary absent in VM; 29/29 applicable non-equivalent semantic mutations killed via manual harness (`M02`/single-site `M34` equivalent, `M16` `UNVERIFIED`). Full `cargo-mutants` requested in CI Handoff to Agent 4. |
| `TxJournal` `fsync` power-loss verification (`M16`) | **UNVERIFIED** | Unobservable on tmpfs/ext4 without block-layer fault injection (`dm-flakey` / `strace`). Requested in CI Handoff to Agent 4. |
| Windows WMI/WinRT/HID live runtime execution | **NOT APPLICABLE** (on Linux host) | Audited statically + unit-tested via mock transports; live Windows verification requires Windows runner (Agent 3/4). |

---

## 14. Structured Handoffs (Agents 2, 3 & 4)

### Handoff to Agent 2 (`uccd`, `ucc-config`, `ucc-dbus`, `ucc-cli`)
1. **[P1 — `HA09-2`] Wire `TelemetryStore` 3s Watchdog & `ThermalSafetyState` in `uccd`:** `TelemetryStore::evaluate_sensor_watchdog_with`, `ThermalSafetyState`, `CoolingController`, and `PowerThermalController` have 0 references in `crates/uccd/src/`. Wire the 3s watchdog into `uccd`'s telemetry/cooling loop and gate manual fan/pump writes on `ThermalSafetyState`.
2. **[P2 — `HA09-4`] Harmonize Charging Threshold Bounds & Wire EC Fallback:** Align `crates/uccd/src/backend/dbus_impl.rs:1693,1729`, `crates/uccd/src/backend/charging.rs:1923`, and `crates/ucc-config/src/manager.rs:335-358` to `20..=95` / `20..=100` (`start < end`), and wire `PlatformBackend::set_charge_thresholds` fallback when battery sysfs is absent.
3. **[P2 — `HA09-5`] Harmonize `SetNVIDIAPowerOffset` Bounds:** Align legacy D-Bus (`crates/ucc-dbus/src/interface.rs:3288`) and sysfs path (`crates/uccd/src/backend/nvml_cache.rs:405`) from `-1000..=1000 W` to `CoreCommand`'s `-50..=100 W`.
4. **[P3 — `HA-11`] Fractional `tablePump.temp` in `ucc-config`:** `crates/ucc-config/src/import.rs:1029` still uses `require_strict_int` on `tablePump.temp`; align with `ucc-core`'s finite-float rounding (`f64::round()`).

### Handoff to Agent 3 (Packaging, Windows Preview, Kernel `uwcc-rs`, GUI)
1. **[P2 — `HA09-3`] Windows Preview `0x0751` Manual-Mode Latch:** Coordinate whether `WindowsWmiEcBackend::set_tdp` and `set_perf_profile(1|3)` should keep `latch_ufme = false` on `0x1A` chassis until the signed KMDF dead-man driver lands in Windows GA.
2. **[Info — `HA-10`] Slint GUI Wire Forward-Compatibility:** Plan `#[serde(other)]` / `GetStateSnapshotResponseDto` / `event_seq` before freezing the v1.3.0 Slint client contract.
3. **[Sign-off]** Architecture documentation owner review & sign-off for `docs/architecture/HIGH_ASSURANCE_CORE_REPORT.md`.

### Handoff to Agent 4 (CI / Verification / E6 Evidence — Autonomous Request Log)
*(Logged autonomously while Agent 4 completes its optimization stage.)*
1. **CI Gate — Formal & Sanitizer Nightly:** Add nightly CI jobs for `cargo-kani`, `miri` (for `ucc-hardware`/`ucc-lighting` pure-Rust FFI helpers & `sysfs.rs`), and `-Z sanitizer=thread,address` against `ucc-daemon-core` & `ucc-hardware`.
2. **CI Gate — Structural & MC/DC Coverage:** Add `cargo-llvm-cov --branch` (and nightly `-C instrument-coverage=mcdc`) reporting for safety-critical modules (`arbiter.rs`, `state.rs`, `lease.rs`, `tx.rs`, `journal.rs`, `telemetry.rs`, `cooler.rs`, `cooling.rs`, `sysfs.rs`, `nvml.rs`).
3. **CI Gate — `cargo-mutants` & `fsync` Fault Injection (`M16`):** Run `cargo-mutants` on `ucc-contracts`, `ucc-core`, and `ucc-daemon-core`, plus an `strace`/`dm-flakey` durability test verifying `TxJournal` `fsync` + parent-dir `fsync` ordering.
4. **CI Gate — HA-08 Benchmark Regression Tracking:** Run `cargo test --release -p ucc-daemon-core --test ha_perf_bench -- --ignored --nocapture` on a dedicated runner to track P99/P99.9 latency and `lifecycle_safe_state_shutdown <= 250 ms` across commits.
5. **E6 Hardware-in-the-Loop Evidence:** Collect real-hardware E6 logs on Uniwill `0x1A` + `uwcc-rs` kernel module confirming `SAFE-HW-003` (`80°C` fan floor), deadman auto-restore on `SIGKILL`, and Windows runner verification of `windows_wmi` / `windows_display` / `windows_hid`.


## v1.3.0-rc.1 Status Addendum
- **Kani harnesses:** `8` inline `#[kani::proof]` harnesses under `#[cfg(kani)]` (`5` in `crates/ucc-core/src/kani_proofs.rs`, `3` in `crates/ucc-daemon-core/src/kani_proofs.rs`); no separate `verification/` workspace yet.
- **Fuzz corpus:** `0` `cargo-fuzz`/LibFuzzer targets; `2` static corpus tests (`crates/ucc-config/tests/config_and_import_fuzz_corpus.rs`, `crates/ucc-hardware/tests/metrics_and_ble_fuzz_corpus.rs`).
- **Windows journal sync:** `crates/ucc-daemon-core/src/journal_guard.rs` uses best-effort `dir.sync_all()` on Windows (ignoring `ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED`).
- **Watchdog clock boundary:** `telemetry.rs` `Awake` uses strict `>`, `OpDeadline::Boot::is_expired` uses `>=`.
