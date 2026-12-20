# Coding Standard (`ucc-rusted`)

Normative engineering rules for Rust production crates, the self-contained Rust/Slint GUI (`crates/ucc-ui`, `crates/ucc-i18n`), and the frozen legacy C++20/Qt6 GUI (`ucc-gui/`). Baseline toolchain: MSRV `1.89` (root workspace), `1.95` (`crates/ucc-ui`), CI channel `1.99.1` (`rust-toolchain.toml`), Rust Edition `2021`.

## 1. DAL-A / Power-of-10 Engineering Rules

All production Rust code follows a deterministic, bounded subset inspired by DAL-A and NASA/JPL Power of Ten (Po10):

| Rule | Limit / Requirement | Rationale |
|---|---|---|
| **File length** | `<= 500` LOC (non-generated source files) | Bounds review scope, merge conflicts, and cognitive load. |
| **Function length** | `<= 60` LOC | Enforces single responsibility and predictable control flow. |
| **Cyclomatic complexity** | `CC <= 10` per function | Keeps branch coverage and fault-path reasoning tractable. |
| **Zero runtime panics** | Zero `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()` in production crates | Daemon and UI must degrade explicitly via `Result` / `Option` and structured errors. Recover poisoned `Mutex`/`RwLock` guards with `.unwrap_or_else(\|e\| e.into_inner())`. |
| **Memory safety (`unsafe`)** | `#![forbid(unsafe_code)]` in `ucc-core`, `ucc-contracts`, `ucc-daemon-core`, and the `ucc-ui` binary (`crates/ucc-ui/src/main.rs`) | Isolates `unsafe` strictly to audited FFI/OS boundaries (`ucc-hardware`, `ucc-dbus` Win32 pipe, `kernel/uwcc-rs`). `crates/ucc-ui/src/lib.rs` uses `#![deny(unsafe_code)]` only because Slint's `vtable 0.5.1` emits a local `#[allow(unsafe_code)]` inside `ItemTreeVTable_static!`. |
| **Symlink-safe & atomic I/O** | Open with `libc::O_NOFOLLOW` (under `#[cfg(unix)]`, never hardcoded octal `0o400000`). Persist state via sibling temporary file → `sync_all()` → atomic `rename()` → parent directory `sync_all()` | Eliminates symlink traversal, TOCTOU races, and torn config/journal writes on crash or power loss. |
| **Injected time (`Clock`)** | Use `ucc_hardware::traits::Clock` (or the centralized time helper in `ucc-ui`) instead of raw `Instant::now()` / `SystemTime::now()` | Enables deterministic testing across monotonic awake time (`CLOCK_MONOTONIC`), boot time (`CLOCK_BOOTTIME`), and wall clock. |
| **Zero `sleep` in tests** | Zero `std::thread::sleep` / `tokio::time::sleep` in unit or integration tests | Prevents flaky timing-dependent tests; use fake `Clock`, channels/barriers, or `tokio::time::pause()`. |
| **Zero host hardware I/O in tests** | Never read/write host `/sys`, `/proc`, or `/dev` in tests | Use `SysfsRoot` fixtures and mock `PlatformBackend` / `LightingTransport` / `Authorizer` implementations. |
| **Domain invariants** | Reject pump code `1` (`V12`) everywhere; enforce `MAX_DBUS_JSON_PAYLOAD_BYTES` (256 KiB); Polkit authorization via `system-bus-name` only (never `unix-process` PID) | Hard safety and security boundaries shared across daemon, CLI, and UI. |

### Static Enforcement (`clippy.toml`)

Root `clippy.toml` bans direct calls to raw `std::fs` helpers, `Path::is_file` / `Path::exists`, `Instant::now`, and `SystemTime::now` via `disallowed-methods`. Existing call sites inside the workspace (measured baseline: `1,792` in the root workspace and `24` in `crates/ucc-ui`) are burned down under the ratchet policy below; narrowly scoped `#[allow(clippy::disallowed_methods)]` requires a `// SAFETY:` or `// RATIONALE:` comment explaining why the call site is the single approved wrapper (for example, `RealClock::monotonic_now` or `SysfsRoot`). Until burn-down completes, run the hard workspace lint gate with `-D warnings -A clippy::disallowed_methods` and track `disallowed-methods` separately with `-W clippy::disallowed_methods`.

## 2. Severity Levels & Ratchet-Baseline Policy

Findings from automated gates (`clippy`, `xtask`, complexity checks) and code review are classified as:

| Level | Definition | Policy |
|---|---|---|
| **P0** | Crash, panic path in prod, UB, unsafe escape, privilege escalation, hardware safety violation (e.g., pump `V12`, D3cold wakeup) | Immediate block. Must be `0` everywhere. |
| **P1** | Broken invariant, TOCTOU / symlink-following I/O, missing `O_NOFOLLOW`, non-atomic persistence, cross-boundary dependency leak, raw host I/O in tests | Immediate block for new/modified code; top priority burn-down in legacy code. |
| **P2** | Structural/Po10 debt: file `> 500` LOC, fn `> 60` LOC, `CC > 10`, raw `Instant::now`/`SystemTime::now`, raw `std::fs` call, `sleep` in test | `0` allowed in new files and `crates/ucc-ui`; ratcheted downward in existing workspace crates. |
| **P3** | Minor style, naming, doc-comment, or formatting inconsistency | `0` allowed in new files and `crates/ucc-ui`; clean up opportunistically when touching a file. |

**Ratchet-baseline rules:**

1. **New files and `crates/ucc-ui` production modules:** strict target of **0 P0 / 0 P1 / 0 P2 / 0 P3**.
2. **Existing root workspace crates:** baseline counts may only stay equal or decrease per PR; regressions fail CI.
3. **Splitting legacy files:** when decomposing a file that exceeds 500 LOC, extract cohesive submodules rather than creating grab-bag `utils.rs` or `helpers2.rs` files.
4. **Tests:** test modules should also stay `<= 500` LOC per file; split monolithic `tests.rs` files by domain (`tests/<area>.rs`).

## 3. Legacy C++20/Qt6 GUI Policy (FROZEN)

The transitional C++20/Qt6 GUI (`ucc-gui/`, referenced as `src/gui/` in older planning documents) is **LEGACY / FROZEN**:

- **Allowed changes:** P0 and P1 bug/security fixes only, plus minimal `clang-tidy` / ASan / TSan verification.
- **Forbidden changes:** new product features, visual redesigns, or adding `KF6`, `Plasma`, `QML`, or `Qt6Bluetooth` dependencies (`ADR-01`, `ADR-03`).
- **Explicit exclusion:** `ucc-gui/` (`src/gui/`) is **explicitly EXCLUDED** from the `< 500 LOC` file-length refactor mandate. Do not split `MainWindow.cpp` or other legacy Qt6 files solely to meet Rust Po10 line limits.
- **Retirement:** scheduled for full removal in `v2.0.0 GA` once the Rust/Slint GUI completes cutover per `ADR-14`.

## 4. Self-Contained Rust/Slint GUI Rules (`crates/ucc-ui`, `crates/ucc-i18n`)

1. **Toolkit decision (`ADR-14`):** `crates/ucc-ui` (Slint `=1.19.1`, MSRV `1.95`) and `crates/ucc-i18n` (ICU4X `2.4`, MSRV `1.89`) form the sole target desktop GUI stack.
2. **Workspace & lockfile isolation (`PROD_LOCK_NO_SIM_OR_UI_DEPS`):**
   - `crates/ucc-ui`, `crates/ucc-i18n`, and `third_party/softbuffer` remain in `[workspace].exclude` in the root `Cargo.toml`.
   - Zero simulation-stand (`tools/`) dependencies may enter `crates/ucc-ui`, and zero Slint/winit/UI dependencies may enter root daemon/core `Cargo.lock` (enforced by `xtask phase3-check` gate `PROD_LOCK_NO_SIM_OR_UI_DEPS`).
   - All mock/render harness code (`render/`, `--mock-window`, `--render`, `--bench`) is gated behind `#[cfg(any(test, feature = "render-png"))]`.
3. **Wayland & D3cold invariants:**
   - **Zero D3cold GPU wakeups (`ADR-04`):** skip live dGPU telemetry requests when PCI `power/runtime_status != "active"` (dGPU in `d3cold`).
   - **Side-effect-free inspection:** opening the Summary or dGPU page must never change the MUX mode, active profile, or renderer. MUX switches require explicit user confirmation; draft budget edits remain uncommitted until saved.
   - **Wayland alpha preservation:** Slint's software CPU renderer produces premultiplied alpha. `wl_shm` buffers must use `Argb8888` so translucent surfaces and rounded window edges composite correctly.
4. **`third_party/softbuffer` patch retirement trigger:**
   - `third_party/softbuffer` vendors `softbuffer 0.4.8` (MIT OR Apache-2.0) solely to switch two `wl_shm` allocation sites in `src/backends/wayland/buffer.rs` to `Argb8888` (see `third_party/softbuffer/UCC.md`).
   - **Retirement trigger:** remove the `[patch.crates-io]` override and delete `third_party/softbuffer/` once upstream `softbuffer` exposes caller-controlled pixel format / alpha selection and Wayland software rendering passes visual verification without alpha regression.

## 5. Pre-Commit Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo run -q -p xtask --locked --offline -- check-versions
cargo run -q -p xtask --locked --offline -- phase3-check
```
