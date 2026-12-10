# High-Assurance Simulation & Hardware Verification Report (Wave HA — Agent 3)

- **Repository**: `Frixlt/UCC`
- **Branch**: `polish/v1.2.1-agent3` (synced with `origin/polish/1.2.0` @ `c104af1d`)
- **Agent Scope**: Agent 3 (`tools/ucc-sim-runtime/**`, `tools/ucc-sim-cal/**`, `tools/ucc-sim-periph/**`, `tools/ucc-sim-verify/**`, `tools/ucc-safety-contract/**`, `tools/ucc-cleanroom-sim/**`, `tools/ucc-spec-gen/**`, `tools/cleanroom-stubs/**`, `tools/driver-in-vm/**`, `kernel/uwcc-rs/**`, `specs/hardware/**`, `docs/hardware/N133MRO62_GEN.md`, `docs/architecture/HIGH_ASSURANCE_SIMULATION_REPORT.md`)
- **Engineering Rigor Standard**: Oriented toward DO-178C DAL A / DO-333 / DO-330 / ARP4754B / ARP4761A / IEC 61508 SIL 4 engineering practices (**explicitly no claim of formal certification or third-party qualification**).
- **Evidence Integrity Rule**: Every verification claim below is backed by direct test execution, measured benchmarks, or explicit `BLOCKED` / `UNVERIFIED` classification where container/hardware prerequisites (QEMU, KVM, kernel headers, HIL, Kani, Syzkaller, 7-day real canary) are absent.

---

## 1. Audited Components & Key High-Assurance Changes

| Component | Scope | Wave HA Hardening Delivered |
| :--- | :--- | :--- |
| `tools/ucc-safety-contract` | Independent 4-Way Safety Oracle (`B6` / `C11`) | Expanded catalog from 13 to **21 invariants** (`SAFE-HW-006..009`, `SAFE-CTRL-004..005`, `SAFE-TIME-004..005`), tightened `SAFE-HW-003` (`<30%` manual fan at `>=90 C`), strengthened B6 manifest guard (`ucc-core`, `ucc-daemon-core`, `ucc-contracts` forbidden). |
| `tools/ucc-sim-runtime` | Mode A/B/C runtime, scheduler, snapshot, trace, fault engine, M16 harness | Atomic `pop_next` + `pop_next_if_le`, bounded `FaultEngine::fired_log`, `#[serde(deny_unknown_fields)]` + pre-parse byte caps (`MAX_SNAPSHOT_JSON_BYTES`, `MAX_TRACE_JSON_BYTES`), strict `SimTrace` `seq` monotonicity, semantic `try_restore()` checks, GPU peak temp mirroring to oracle, `mode_b_ipc` bounded `read_line` + `env_clear()` + worker cap, B6-isolated `FourWayOracle` check in `m16_integration.rs`, Mode A golden KATs, Mode C Monte Carlo ensemble, `MF-01..MF-05` multi-fault tests, virtual soak test, and zero-dep `ha3_perf_bench`. |
| `tools/ucc-sim-cal` | 3-node thermal calibration & holdout validation | Added asymmetric safety metrics (`mae`, signed `bias`, `max_underprediction_cpu/gpu_c`, `peak_temp_err_cpu_c`, `transient_deriv_rmse_c_per_s`), `SplitTimestampOverlap` leakage rejection, Jacobian pairwise collinearity cosine (`max_collinearity_cosine`), `pump_cooling_gain >= 0.0` for air-only laptops, and independent 4th-order RK4 ground-truth validation (eliminating inverse crime). |
| `tools/ucc-cleanroom-sim` | Tier 0/1/2 IT5571 EC & ACPI `INOU0000` bridge | Fixed MCS-51 Timer 1 free-running under Timer 0 Mode 3 (including `tick_timers` fast-path guard), fixed SMFI SPI Follow Mode CS# deassert (`0xFE`) on `ECINDDR` reads, rejected empty ROM in `It5571Vm::from_rom`, added `step_thermal_autonomous_priority`, capped `tier2-oem-runner` ROM read (`256 KiB`) and `--max-steps` (`100M`), checked `0x0455` in `ver_ok`, capped `MAX_SSDT_COUNT = 64`, added differential `It5571Vm` vs `Tier2It5571Vm` + SMFI/Timer/ALU tests. |
| `tools/ucc-sim-periph` | Virtual HID/BLE & 8000 Hz input pipeline | Added `BoundedInputPipeline::forget_device()` to prevent hotplug soak exhaustion (`MAX_TRACKED_DEVICES = 1024`) + zero-dep `periph_perf_bench`. |
| `tools/ucc-sim-verify` | Property tests, exhaustive FSM, bug corpus, verifier fault-injection | Added `tests/ha3_09_verifier_mutation.rs` covering **15/15 HA3-09 negative-input / fault-injection categories** across all **3 classes (`Production`, `Simulator`, `Oracle`)** with **0 undetected scenarios** (deterministic fault-injection suite; not automated AST mutation testing via `cargo-mutants`). |
| `kernel/uwcc-rs` & `tools/driver-in-vm` | Linux kernel driver (`no_std` Rust + C ACPI shim) & QEMU VM harness | Fixed modular `u64` wraparound in `WmiRingBuffer`, returned `-22` (`-EINVAL`) on null pointers in `uwcc_rs_wmi_peek`, silenced standalone test warning in `validation.rs`, kept `uwcc_deadman_work` pinned exclusively to `UWCC_SYSTEM_WQ` (deferring while `suspending=true` and re-arming on `PM_POST_*` to eliminate cross-workqueue `dwork->wq` races), replaced unaligned `readw(tpnv + 0x31)` with bytewise `readb`, hardened `run_driver_in_vm.py` (`MAX_TIMEOUT_SECS`, `MAX_SERIAL_LINES`, `MAX_OBS_LOG_BYTES`, `--require-debug-kernel`, expanded `DMESG_BAD_PATTERNS`). |

---

## 2. Verification & Validation Methodology (`HA3-01`)

To prevent **circular verification** (DO-330 TQL-4/5 tool-qualification principle):

1. **Epistemic Isolation (`B6`)**: `tools/ucc-safety-contract` has zero dependencies on `ucc-hardware`, `uwcc-rs`, `ucc-spec-gen`, `ucc-core`, `ucc-daemon-core`, `ucc-contracts`, or `HardwareSpec`, and forbids `macro_rules!`, `std::fs`, `include_str!`, and `build.rs` in production sources.
2. **Elimination of `m16_integration.rs` B6 Leak**: `SimulatedHardwarePlane::independent_safety_violations` previously checked `ucc_contracts::FORBIDDEN_PUMP_VOLTAGE_CODE` directly; it now evaluates `ucc_safety_contract::FourWayOracle` on `ObservedPumpVoltage::RawCode`.
3. **Elimination of Thermal Calibration Inverse Crime**: `ucc-sim-cal` previously validated Backward Euler only against Backward Euler synthetic trajectories. Added `ha3_06_independent_rk4_reference_quantifies_backward_euler_underprediction` using an independent 4th-order Runge-Kutta (`h = 10 ms`) ODE integrator.
4. **Remaining Known Circularity / Refinement Gaps** (documented honestly):
   - `ucc-sim-verify/src/bug_corpus.rs` exercises real production crates on **13/16** bugs; **3/16** (`BUG-09` kernel `fan_writers` TOCTOU, plus `BUG-11` and `BUG-14` whose target mechanisms remain userspace shadow models) are explicitly tracked as shadow-modeled.
   - `SimRuntime` maintains both a 1-node legacy `ThermalPlantStep` and the 3-node `AdversarialPlantEnvelope`; all high-assurance thermal margin evaluations (`evaluate_thermal_margin`, `ucc-sim-cal`) use the 3-node coupled model.

---

## 3. Formal Verification, Invariants & Tool Applicability (`HA3-02`)

| Invariant Domain | Formal Property | Verification Mechanism | Status |
| :--- | :--- | :--- | :--- |
| Causal Scheduler | Strictly monotonic `(t_ns, phase, microstep, source_id, seq)`; retro-events rejected atomically without mutating `same_time_count` or queue | Unit + fault-injection + `try_restore` frontier check | **VERIFIED (bounded)** |
| `WriteState` FSM (`C04`) | Closed 11-state graph; `RolledBack` forbidden if any entry is `OutcomeUnknown` / unresolved; no auto-retry on `CompensationConflict` | Exhaustive BFS in `ucc-sim-verify` + `FourWayOracle` | **VERIFIED (bounded model)** |
| Ownership Fencing (`C01`) | At most one non-zero monotonic owner generation per physical domain; zero/stale/fenced writes rejected | `FourWayOracle` + `ucc-daemon-core` integration + CI nightly `tla-model-check` (`ucc_core_arbiter_lifecycle.tla`) | **VERIFIED (unit & oracle; CI TLA+ wired, local `tlc` BLOCKED)** |
| Dead-Man Safety (`C03`) | `T_deadman + latency_to_safe + uncertainty < thermal_margin`; manual fan forbidden unless `Armed` | `FourWayOracle` + `kernel/uwcc-rs/src/validation.rs` | **VERIFIED (model & unit)** |
| Boot-ID Fencing (`C08`) | Zero or mismatched `boot_id` expires persisted `Boot` leases immediately | `ucc-core` + `FourWayOracle` | **VERIFIED (unit & oracle; formal proof BLOCKED)** |
| **Formal Tool Applicability** | **Kani** (recommended for `kernel/uwcc-rs/src/{ring_buffer,validation}.rs` & `ucc-sim-runtime/src/math.rs`), **Loom** (recommended for `ucc-daemon-core` / `mode_b` atomics), **TLA+/TLC** (recommended for `WriteState` + multi-domain compensation protocol) | Container lacks `kani`, `tlc` | **BLOCKED (external CI / Agent 4 handoff)** |

---

## 4. Determinism & Execution Mode Contracts (`HA3-03`)

- **Mode A (Bit-Exact Deterministic)**: `#![forbid(unsafe_code)]`, `clippy::disallowed_types = "deny"` (zero `HashMap`/`HashSet`), zero `SystemTime::now()`/`Instant::now()` in Mode A simulation logic (within `tools/ucc-sim-runtime` and `tools/ucc-sim-periph`, wall-clock `Instant::now()` is confined strictly to `mode_b_ipc.rs` IPC timeouts and benchmarks), canonical `-0.0 -> 0.0` float serialization, streaming FIPS-180-4 SHA-256 `WorldSnapshot` digests, and pinned golden KATs (`ha3_03_mode_a_det_rng_and_snapshot_golden_kat`).
- **Mode B (Real Multi-Process Native IPC)**: Live `UnixListener`/`UnixStream` child workers communicating with production `ucc-daemon-core::ActionExecutor` + `LeaseManager`, hardened with `env_clear()`, `MAX_IPC_LINE_BYTES = 64 KiB`, and `normal_workers.clamp(1, 32)`. Non-deterministic OS scheduling interleavings are witnessed and SHA-256 digested.
- **Mode C (In-Process Statistical Monte Carlo Ensemble vs HIL `STAND.MODE-C`)**: `ha3_03_mode_c_statistical_monte_carlo_ensemble` executes 32 independent seeded power-perturbation runs (`DetRng::from_seed_and_label`) in-process and computes mean, standard deviation, 95% confidence interval half-width, and p95 tail temperature. Hardware-in-the-loop `STAND.MODE-C` (real physical hardware target validation) remains `BLOCKED` on external HIL.

---

## 5. Independent Safety Oracle Architecture (`HA3-04`)

`FourWayOracle` evaluates **21 mandatory invariants** across 4 orthogonal domains with strict C11 dominance (`Violation > InfrastructureError > Inconclusive > Pass / Unsupported`):

- **Hardware / Plant (`SAFE-HW-001`..`009`)**: CPU `Tj_max`, GPU ceiling, zero/low (`<30%` at `>=90 C`) manual fan floor, `PumpVoltage::V12` prohibition, sensor plausibility fail-closed, EC register write allowlist/RMW/force-clear, power limit hierarchy (`PL1 <= PL2 <= PL4`, `PWUP <= 7`), battery charge thresholds (`[20, 100]%`, `start + hyst <= end`), and thermal physical causality (`T >= T_amb - tol`, `|dT/dt| <= max_slew`).
- **Controller / WriteState (`SAFE-CTRL-001`..`005`)**: No false `RolledBack`/`Committed`, closed 11-state transitions & no conflict auto-retry, ownership fencing, safety-first compensation order (cooling before power), and Desired/Applied/Observed consistency.
- **Temporal / Dead-Man (`SAFE-TIME-001`..`005`)**: Dead-man thermal margin inequality, fail-closed manual fan without armed lease, `boot_id` reboot fencing, monotonic heartbeat seq/gen & non-stale deadlines, and suspend/resume safe auto-cooling lifecycle.
- **Trace Completeness (`SAFE-TRACE-001`..`002`)**: Null-execution negative control (empty trace or 0 positive witnesses never returns `Pass`) and `TraceGap` / clock monotonicity detection.

---

## 6. Fault Injection, FMEA & Multi-Fault Matrix (`HA3-05`)

- **Compound Multi-Fault Scenarios (`MF-01`..`MF-05`)**: Executed in `tools/ucc-sim-runtime/tests/ha3_high_assurance_tests.rs` covering write timeout + EC thermal override during compensation, `AfterEffectBeforeAck` (`OutcomeUnknown`), fan-stuck-0% + high CPU/GPU thermal load, retroactive event injection, and snapshot/restore digest equivalence under active fault rules.
- **ACPI Bridge WMI-Queue-Full vs Autonomous EC Thermal Override**: Preserved atomic rollback semantics in `Inou0000AcpiBridge::step_thermal` (Wave 2 contract) and added `step_thermal_autonomous_priority()` modeling real physical EC behavior where autonomous thermal override executes regardless of host WMI queue saturation (`wmi_dropped = true`).

---

## 7. Thermal & Physical Model Validation (`HA3-06`)

- **Asymmetric Safety Metrics**: `TrajectoryMetrics` now tracks `mae_cpu_c`, `mae_gpu_c`, signed `bias_cpu_c` / `bias_gpu_c`, safety-critical `max_underprediction_cpu_c` / `max_underprediction_gpu_c` (`max(obs - pred, 0)`), `peak_temp_err_cpu_c`, and `transient_deriv_rmse_c_per_s`.
- **Leakage Prevention & Identifiability**: `calibrate_thermal_plant` rejects overlapping `boot_ns` timestamps between `train` and `holdout` (`SplitTimestampOverlap`), allows `pump_cooling_gain >= 0.0` for air-only platforms, and reports full 8-parameter Jacobian pairwise collinearity (`max_collinearity_cosine`) alongside 1D finite-difference sensitivity.
- **Independent ODE Cross-Check**: `ha3_06_independent_rk4_reference_quantifies_backward_euler_underprediction` verifies Backward Euler against a 4th-order RK4 integrator (`h = 10 ms`), confirming bounded RMSE (`< 1.0 C`) while explicitly surfacing Backward Euler's numerical damping underprediction bias.

---

## 8. IT5571 & Firmware Fidelity: Confirmed vs `UNKNOWN/UNVERIFIED` (`HA3-07`)

| Area | Status | Notes |
| :--- | :--- | :--- |
| MCS-51 255-opcode ISA, cycle counts, PSW (`CY/AC/OV/P`), `0xA5` fail-closed | **CONFIRMED** | Exhaustive `match`, differential `It5571Vm` vs `Tier2It5571Vm` parity verified on `cleanroom_ec_8051.asm` |
| Timer 0 Mode 3 + Timer 1 free-run & SMFI SPI Follow Mode CS# (`0xFE`) | **CONFIRMED** | Fixed in `tier2_it5571.rs` and covered by unit tests |
| `specs/hardware/uniwill/n133mro62.toml` <-> `kernel/uwcc-rs/src/validation_gen.rs` <-> `kernel/uwcc-rs/src/validation.rs` | **CONFIRMED** | Zero-diff + exhaustive 65,536 x 256 parity test (`26/26` `ucc-spec-gen` tests PASS: 11 top-level + 15 `kernel_validation::tests`) |
| `Tier1EcModel` window (`0x0400..=0x0FFF`) vs legacy PWM `0x1804`/`0x1809` | **KNOWN BOUNDARY** | `Tier1EcModel` models `0x0400..=0x0FFF` XRAM; legacy `0x1804`/`0x1809` remain outside Tier 1 |
| IT5571 SoC peripherals (`INTC`, `KBC`, `PMC1..5`, `GPIO`, `PWM/Tach`, `ADC`, `SMBus`, `ETWD`, `eSPI/PECI`), `MPAGE`/`MCCR`, extended SFRs | **UNKNOWN / UNVERIFIED** | Flat XDATA RAM without hardware FSMs; requires OEM datasheet / HIL |
| Dynamic OEM ROM runtime thermal/fan loop beyond 9 static ID/cap bytes | **UNVERIFIED (HIL-gated)** | `tier2-oem-runner` validates 9 static bytes against out-of-repo HIL snapshot |

---

## 9. Kernel Driver (`kernel/uwcc-rs`) & `driver-in-vm` Audit (`HA3-08`)

- **Host-Verified (`rustc --edition 2021 --test -D warnings`)**: **22/22 PASS** (7 `ring_buffer.rs` tests including `u64::MAX` wraparound + 15 `validation.rs` tests), 0 warnings.
- **Static C/Rust Fixes Applied**:
  - `ring_buffer.rs`: modular `wrapping_sub`/`wrapping_add` arithmetic across `u64::MAX`.
  - `uwcc_rs.rs`: `uwcc_rs_wmi_peek` returns `-22` (`-EINVAL`) on null output pointers + wrap-safe cursor fast-path.
  - `acpi_shim.c`: single-workqueue pinning (`UWCC_SYSTEM_WQ` only, deferred while `suspending=true` and re-armed on `PM_POST_*` — never `system_freezable_wq`); bytewise `readb` composition replacing unaligned `readw(tpnv + 0x31)`.
  - `run_driver_in_vm.py`: bounded `--timeout <= 600s`, `MAX_SERIAL_LINES = 200_000`, `MAX_OBS_LOG_BYTES = 16 MiB`, `--require-debug-kernel`, and expanded `DMESG_BAD_PATTERNS` (`BUG: KASAN:`, `BUG: KCSAN:`, `UBSAN:`, `lockdep_rcu_suspicious`, `possible circular locking`, `soft lockup`, `hard LOCKUP`, `BUG: sleeping function`, `slab-out-of-bounds`, `use-after-free`).
- **Explicitly `BLOCKED` in Sandbox**: Live QEMU/KVM `driver-in-vm` boot, out-of-tree Kbuild compilation, KASAN/KCSAN/UBSAN/Lockdep/KCOV/Syzkaller runs (`qemu-system-x86_64`, `/dev/kvm`, `/usr/lib/modules`, `clang`, `syzkaller` are absent in this container).

---

## 10. Negative-Input & Fault-Injection Suite of the Verifier (`HA3-09`)

Executed `cargo test --manifest-path tools/Cargo.toml --locked --offline -p ucc-sim-verify --test ha3_09_verifier_mutation`:

- **Total Categories Covered**: **15 / 15** (`C01`–`C15`)
- **Target Classes Covered**: **3 / 3** (`Production`: 9 fault scenarios, `Simulator`: 5 fault scenarios, `Oracle`: 1 compound fault scenario covering null-exec bypass & limit weakening)
- **Detection Result**: **15 / 15 negative-input / fault-injection scenarios caught, 0 undetected** (explicitly a deterministic hand-authored fault-injection suite, **not** an automated AST mutation kill rate from `cargo-mutants`)
- **Complement**: `bug_reintroduction.rs` (**17/17 PASS**, 13/16 cases wired directly to production `ucc-core`/`ucc-contracts`/`ucc-hardware`/`ucc-daemon-core` SUTs and 3/16 shadow-modeled checks for kernel `BUG-09`, Windows CTGP `BUG-11`, and FSM retry-loop `BUG-14`), `exhaustive_fsm.rs` (**2/2 PASS**, aligned with canonical 11-state `WriteState`), `property_tests.rs` (**11/11 PASS**, including `ucc-config` bounds parity).

---

## 11. Replay, Snapshot, Time-Travel (`HA3-10`) & Isolation/Security (`HA3-11`)

- `WorldSnapshot` and `SimTrace` now enforce `#[serde(deny_unknown_fields)]`, pre-parse byte ceilings (`8 MiB` / `2 MiB`), `MAX_SCENARIO_NAME_LEN = 256`, strict `SimTrace` `seq` monotonicity, and `try_restore()` semantic checks (`max_same_time_microsteps > 0`, no queued events at/behind `causal_frontier`).
- **Isolation Audit**: `0` `unsafe` blocks, `0` `HashMap`/`HashSet`, `0` `/dev/uwcc` / `/dev/hidraw*` / `/sys/class` host device I/O across `tools/` Rust crates; `0` simulation-only dependencies in root `Cargo.lock`; `mode_b_ipc.rs` isolates child environment via `env_clear()`.

---

## 12. Soak Stability (`HA3-12`) & Measured Performance Benchmarks (`HA3-13`)

- **Accelerated Virtual Soak (`HA3-12`)**:
  - `ha3_12_accelerated_virtual_soak_bounded_memory_and_determinism` (2,000 ticks + ring-buffer saturation + 20,000 `FaultEngine::check_fault` triggers): **PASS** (`used_bytes <= 256 KiB`, `FaultEngine::fired_log` capped at `<= 16,384` with strictly monotonic `seq`).
  - `ha3_12_hotplug_forget_device_prevents_tracked_device_exhaustion` (`1,088` sequential hotplug devices > `MAX_TRACKED_DEVICES = 1024`): **PASS** (`0` drops).
  - **Honesty Boundary**: Accelerated virtual-time soak verifies bounded memory and numerical stability; it **does NOT** substitute for a real 7-day hardware soak/canary (`BLOCKED` on HIL).
- **Measured Release Benchmarks (`HA3-13`, `--bench` optimized profile, zero external deps)**:

| Benchmark | Measured Result |
| :--- | :--- |
| `ucc-sim-runtime` Scheduler Throughput (`50,000` events) | **4,402,000 events/s** (`227.2 ns/event`, `11.36 ms` total) |
| `ucc-sim-runtime` 3-Node Thermal Plant (`10,000` x `100 ms` = `1,000 s` sim) | **9,905,315 steps/s** (**990,531.5x** real-time factor, `1.01 ms` total) |
| `ucc-sim-runtime` `WorldSnapshot` + SHA-256 + `try_restore` (`500` iters) | **80.6 µs/roundtrip** (`40.28 ms` total, digest `5e23a15d1108...`) |
| `ucc-sim-runtime` `BlackBoxRingBuffer` + `to_canonical_json` + `from_json` (`5,000` recs) | **2.13 ms** (`2,234` retained recs, `354,650` bytes JSON) |
| `ucc-sim-runtime` `FaultEngine::check_fault` (`100,000` checks / 8 rules; split into isolated `fault_engine_eval_miss` & `fault_engine_eval_hit` in `polish/v1.2.1-agent3`) | **33.5 ns/check** (`3.35 ms` total, Wave HA baseline) |
| `ucc-sim-periph` 8000 Hz HID Pipeline (`160,000` frames = `20 s` sim) | **35,804,244 frames/s** (**4,475.5x** real-time factor, `0` drops, `p99 = 5,000 ns`) |

---

## 13. Requirements Closure (`REQUIREMENTS_TRACEABILITY.toml`) & Residual Risks (`HA3-14`)

- **Traceability Inventory (`1.2.0` release: 47 total requirements = `11 M16.*` + `36 STAND.*`)**:
  - **Current `docs/architecture/REQUIREMENTS_TRACEABILITY.toml` status: `0` `verified` (all 75 TOML entries currently `status = "open"`); `2` standalone evidence files (`evidence/STAND.TIER2.evidence.json`, `evidence/STAND.DRIVER.evidence.json`) carry `status = "passed"`:**
  - **Code Ready (awaiting Agent 4 E6 signing / review)**: 31 requirements = **23 automated** (13 Agent 3 `G-SIM`/`G-NUM`/`G-ORACLE`/`G-PROCESS` suites: `STAND.MODE-A`, `STAND.MODE-B`, `STAND.TIER0`, `STAND.TIER1`, `STAND.ORACLE`, `STAND.FAULTS`, `STAND.REPLAY`, `STAND.SNAPSHOT`, `STAND.TIME-TRAVEL`, `STAND.TRACE`, `STAND.DIFF`, `STAND.COVERAGE`, `STAND.INTEGRATION`; 6 Agent 1/2 `M16.*` core/contract/daemon-core checks: `M16.CORE`, `M16.STATE`, `M16.PORTS`, `M16.TRANS`, `M16.LEASES`, `M16.IPC`; plus 4 out-of-scope UI/CLI/migration items owned by Agent 1/2: `STAND.GUI`, `STAND.TUI`, `M16.MIGRATE`, `M16.CLI`) + **2 `G-RELEASE` CI/reproducibility items** (`STAND.GRAPH`, `STAND.TOOLS`, verified via `reproducibility / native packages` in Agent 4 release CI) + **6 `G-E6` hardware-evidence-review items** (`STAND.INGEST`, `STAND.ANALYZE`, `STAND.VERIFY`, `STAND.SPEC`, `STAND.EVIDENCE`, `STAND.TRUSTED-E6`, each requiring `repository + hardware evidence review` before signing).
  - **Passed Standalone Evidence Artifacts (`evidence/STAND.*.evidence.json`, `status = "passed"`; TOML rows still `status = "open"`)**: 2 (`STAND.TIER2` and `STAND.DRIVER`, recorded at `release_revision = "a468d5155331ca6b9f09cdd80e69857b32746407"`, `target_release = "1.2.0"`; require final re-attestation and TOML promotion on final release HEAD).
  - **Explicitly `BLOCKED` on External Hardware / OS / Runtime**: 14 (7 pure/numerical/workload HIL [`STAND.MODE-C`, `STAND.PM`, `STAND.PLANT`, `STAND.CAL`, `STAND.ENVELOPE`, `STAND.PERIPH`, `STAND.INPUT`] + 2 kernel/driver+HIL [`M16.ARBITER`, `M16.LINUX-DEADMAN`] + 5 VM/Windows/7-day canary [`STAND.LINUX`, `STAND.ISOLATION`, `STAND.WINDOWS`, `M16.WIN-PREVIEW-SAFETY`, `STAND.CANARY`]).
- **Residual Risks**:
  1. Unverified IT5571 SoC peripherals (`INTC`, `SMBus`, `eSPI/PECI`, `MPAGE`) outside `0x0400..=0x0FFF`.
  2. Live kernel `uwcc-rs` execution under KASAN/KCSAN/UBSAN/Lockdep/QEMU not runnable in container.
  3. `ucc-sim-cal` real-device calibration parameters remain provisional until HIL thermal captures are ingested.

---

## 14. Structured Handoffs (Agent 1, Agent 2, Agent 4) & v1.3.0–v2.0.0 Roadmap

### Handoff for Agent 1 (Core / Contracts / Safety Invariants)
1. **Production Bug Corpus Wiring**: `13/16` bugs in `tools/ucc-sim-verify/src/bug_corpus.rs` are wired directly to production crates; `BUG-09` (kernel `fan_writers` TOCTOU), `BUG-11`, and `BUG-14` remain shadow-modeled until kernel/target-mechanism harnesses land.
2. **Formal Proof Targets**: Add Kani harnesses for `ucc-core` `WriteState` / `BootTimestamp` fencing and Loom concurrency tests for `ucc-daemon-core` `LeaseManager` / `HardwareArbiter`.

### Handoff for Agent 2 (Daemon / Hardware / UI / Packaging)
1. **Fail-Closed Backend Selection (`A2-RC-007`)**: `crates/uccd/src/backend.rs` now implements fail-closed `resolve_platform_backend_choice_checked`; audit the remaining legacy fallback in `crates/uccd/src/backend/system_info.rs:681`.
2. **Legacy EC PWM Window Parity**: Align `specs/hardware/uniwill/n133mro62.toml` legacy PWM registers (`0x1804`, `0x1809`) with runtime backend validation and document whether they are deprecated or active on target Uniwill SKUs.

### Handoff for Agent 4 (CI / Release / E6 Evidence / Cross-Component Verification)
1. **CI Gate Additions (`.github/workflows/**`)**:
   - **DONE in `phase3/v1.2.0`** (`.github/workflows/build.yml` & `.github/workflows/release.yml`): `ha3_09_verifier_mutation`, `ha3_high_assurance_tests`, and `-D warnings` on `kernel/uwcc-rs` host tests are already wired as CI gates.
   - Upgrade existing `.github/workflows/formal-and-assurance.yml` `driver-in-vm-check` job to run on a KVM+KASAN+Lockdep runner with `--require-debug-kernel` (`STAND.DRIVER`).
   - Add regression-threshold comparison to existing nightly `.github/workflows/formal-and-assurance.yml` `perf-benchmarks` job (`ha3_perf_bench` and `periph_perf_bench`, `HA3-13`).
2. **E6 Evidence Re-Signing & Closure**: Re-attest `STAND.TIER2` & `STAND.DRIVER` (evidence files `status = "passed"` @ `a468d515`, TOML rows `status = "open"`) on the final release HEAD, generate signed E6 attestations for the 23 automated + 2 `G-RELEASE` code-ready `1.2.0` requirements, and complete `repository + hardware evidence review` for the 6 `G-E6` items (`STAND.INGEST`, `STAND.ANALYZE`, `STAND.VERIFY`, `STAND.SPEC`, `STAND.EVIDENCE`, `STAND.TRUSTED-E6`) in `REQUIREMENTS_TRACEABILITY.toml`.

### v1.3.0–v2.0.0 High-Assurance Roadmap
- **v1.3.0**: Ingest real HIL thermal step-response captures into `ucc-sim-cal`, run full KASAN/KCSAN/Lockdep `driver-in-vm` CI gate, and add Kani proofs for `uwcc-rs` `no_std` modules.
- **v2.0.0**: Full TLA+ specification of multi-domain `ProfileTx` + dead-man recovery with TLC model checking in CI, plus hardware-in-the-loop 7-day thermal/power canary automation.

---

## 15. External Audit Release-Blocker Remediation (`UCC-06`, `UCC-07`, `UCC-17`)

Synchronized `polish/v1.2.1-agent3` with `origin/polish/1.2.0` (`c104af1d`, baseline audit SHA `ecf8b6ee60a8bab8d5b9b81a805463e05115a358`) and remediated all 3 Agent 3 release blockers:

1. **`UCC-06` (`kernel/uwcc-rs/src/acpi_shim.c`) — Write-Dispatch Authority Frontier & `OutcomeUnknown` Accounting**:
   - Added `uwcc_ec_write_dispatch_frontier_locked()` under `uwcc_ec_lock`, executed **after** any blocking RMW read (`uwcc_ec_read_locked`) and **immediately before every `acpi_evaluate_object(uwcc_ecrw_handle, ...)` attempt** (including retries).
   - Tracks `dispatched_any` across retry attempts; any post-dispatch fence/failure increments `uwcc_deadman.unknown_outcome_writes` and invalidates the fan cache via `uwcc_invalidate_fan_cache_locked()` so callers treat the in-flight write conservatively as `OutcomeUnknown` until retired.
   - Covered by `test_ucc06_acpi_shim_dispatch_frontier_and_outcome_unknown` in `tools/driver-in-vm/test_driver_in_vm.py` (29/29 pass). Live Kbuild/KASAN/KCSAN/QEMU verification remains **VERIFICATION BLOCKED** in container.
2. **`UCC-07` (`tools/ucc-safety-contract`, `tools/ucc-sim-runtime`) — Scoped Verdict Authority, Provenance & Contradiction Enforcement**:
   - `SimEventPayload::OracleAudit` is now strictly diagnostic and never promotes `self.oracle.verdict` to `Verdict::Pass`; added `SimRuntime::evaluate_run_verdict()` and wired `FourWayOracle::evaluate_scoped()` into `tools/ucc-sim-runtime/src/m16_integration.rs`.
   - Strengthened `OracleOriginProof` with zero-dependency pure-Rust SHA-256 `trace_observation_digest_sha256` / `bind_origin_proof`, per-channel non-SUT observer provenance (`channel_sources`), and same-timestamp cross/within-channel contradiction checks in `evaluate_scoped` while preserving `B6`/`C12` source hygiene (zero new dependencies, zero `macro_rules!`/`std::fs`/`include_str!`).
   - **Agent 4 Handoff (`tools/ucc-stand-ui`, out of Agent 3 scope)**: `tools/ucc-stand-ui/src/session.rs:795-803` treats `Verdict::Inconclusive` from `runtime.run_until()` as `StandUiError::SimulationFailed`, and `tools/ucc-stand-ui/src/lib.rs:525, 538, 545` asserts `Verdict::Pass` after single-step `OracleAudit`. Agent 4 must update Stand UI verdict consumption to distinguish diagnostic `Inconclusive` from `Violation` / `InfrastructureError` or invoke `SimRuntime::evaluate_run_verdict()`.
3. **`UCC-17` (`tools/ucc-sim-runtime/src/plant.rs`) — Continuous-Interval Thermal Excursion Enclosure**:
   - Upgraded `evaluate_thermal_margin` with exact Metzler-system ($\mu_\infty(A)=0$) Peano-kernel upper bound (`max(T0, T1) + 0.125 * h^2 * ||T''(0)||_inf + eps_rk4`) plus left-first adaptive branch-and-bound subdivision (`MAX_SUBDIV_DEPTH=28`, `MAX_SUBDIV_NODES=8192`, `MIN_SUBDIV_DT_S=1e-7`, fail-closed at left endpoint).
   - Catches the exact non-monotonic inter-step excursion reproducer (`CPU=99 °C, GPU=25 °C, Sink=99.5 °C, Ambient=25 °C, limit=99.003 °C, dt=0.27 s`) across all tested step sizes (`0.5 s` down to `0.001 s`), verified by `ucc17_non_monotonic_inter_step_cpu_excursion_detected_at_coarse_step` and `ucc17_non_monotonic_inter_step_gpu_excursion_detected_at_coarse_step`.

4. **`UCC-02` (`kernel/uwcc-rs/src/acpi_shim.c`, `tools/driver-in-vm/test_driver_in_vm.py`) — Kernel IOCTL Origin Verification (`owner_tgid`) & HIL Thermal Ceiling**:
   - Bound `struct pid *owner_tgid` (`get_pid(task_tgid(current))`) on `UWCC_HB_CLAIM` and enforced `uwcc_deadman.owner_tgid == task_tgid(current)` in `uwcc_deadman_ioctl_heartbeat()`, `uwcc_deadman_check_manual_fan_write()`, and `uwcc_deadman_recheck_in_ec_lock()`, rejecting inherited/passed fds or foreign TGIDs with `-ESTALE`/`-EBUSY`. All owner clears route through `uwcc_deadman_clear_owner_locked()` with `put_pid(old_pid)` outside `uwcc_deadman_lock`.
   - Covered statically by `test_ucc02_acpi_shim_ioctl_origin_tgid_binding` (29/29 pass) and wired for live VM execution via `deadman_foreign_tgid_rejected` in `guest_probe.c`. Live Kbuild/KASAN/KCSAN/QEMU and physical HIL thermal-ceiling validation remain **`VERIFICATION BLOCKED`** in container.
5. **`UCC-14` (dGPU D3cold / Power Rail Hardware Validation)**:
   - Userspace Linux PCI `power/runtime_status == "active"` pre-`dlopen` guard is closed in Agent 1 (`41b088f7`), and `kernel/uwcc-rs` strictly reads EC registers via ACPI `ECRR` without touching PCI GPU config space. Physical dGPU power-rail attribution and positive-control hardware validation on target Uniwill hardware remain **`VERIFICATION BLOCKED`** until HIL execution.

- **Honest Verification Status**: **`LOCALLY CLEAN / VERIFICATION BLOCKED`** (local Rust/Python/C syntax checks green; QEMU/KVM, Kbuild, KASAN/KCSAN/UBSAN/Lockdep, HIL, and Kani/Loom/TLC unavailable in container).
