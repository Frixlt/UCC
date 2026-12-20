# AGENTS.md (`ucc-rusted`)

Hybrid Linux laptop control center (`v1.2.0-rc.2`): 12 root workspace crates (`crates/`, MSRV `1.89`, CI toolchain `1.99.1` in `rust-toolchain.toml`, Edition `2021`) + 9 simulation-stand crates (`tools/Cargo.toml`) + Linux kernel driver `kernel/uwcc-rs` (`no_std` Rust + `acpi_shim.c`) + transitional standalone C++20/Qt6 GUI (`ucc-gui/`, scheduled for replacement per `ADR-14` by `v2.0.0 GA`). License: `GPL-3.0-or-later`.

## 1. Task → File Map (jump directly, avoid repo-wide scans)

| Task | Primary files to open |
|---|---|
| Domain types / validation / DTOs (`#![forbid(unsafe_code)]`) | `crates/ucc-core/src/{profile,fan,cooling,cpu,power,charging,dto}.rs` |
| M16 contracts / arbiter / tx / journal / leases (`#![forbid(unsafe_code)]`) | `crates/ucc-contracts/src/`, `crates/ucc-daemon-core/src/{state,lease,arbiter,lifecycle,tx,journal,executor,executor_dispatch,event_bus}.rs` (`StateStore` `ArcSwap`, `LeaseManager`, `HardwareArbiter` P0–P4, `LifecycleCoordinator`, `ProfileTxEngine` + `TxJournal`, `ActionExecutor` domain locks, `EventBus`) |
| Config persistence / backups / offline import | `crates/ucc-config/src/{manager,persistence,settings,import,platform_paths}.rs` |
| EC ioctl / fans / CPU / BLE / NVML / WMI / EFI MUX | `crates/ucc-hardware/src/{platform,ioctl,sysfs,fan_controller,cooler,bluez_cooler,nvml,windows_wmi,efi_mux}.rs`, `uwcc/` (`is_deadman_lease_claimed()`, `SMRW(0, 12)`, `ramfan.rs` RamFan 1.5), `cpu/`, `devices/`, `telemetry/` |
| Keyboard RGB & Lightbar (`048D:600B/CE00/7001/7000`) | `crates/ucc-lighting/src/{keyboard,lightbar,transport,hid_transport}.rs` |
| D-Bus API & Windows Named Pipe IPC | `crates/ucc-dbus/src/{interface,backend,auth,proxy,ipc,named_pipe}.rs` (Win32 overlapped `NamedPipeServer`), `uccd/com.uniwill.uccd.{conf,policy}` |
| Root daemon, `UccdFacade` & M15.9 workers | `crates/uccd/src/{main,orchestrator,facade,backend,lid,sleep_state,windows_service}.rs` (`UccdFacade`, `uccd-worker-wmi`, `uccd-worker-pow`, `uccd-worker-tel`), `backend/{charging,cooling,cpu,dbus_impl,display_mux,lighting_power,nvml_cache,profile_readback,profile_rollback,profile_tx,system_info}.rs` |
| Oneshot helpers | `crates/uccd/src/bin/{ucc-hardware,ucc-sleep,ucc-import-check}.rs` |
| CLI / Tray / Session Agent | `crates/ucc-cli/src/`, `crates/ucc-desktop/src/`, `crates/ucc-session-agent/src/` |
| Linux kernel driver (`uwcc-rs`, `INOU0000`) | `kernel/uwcc-rs/src/{uwcc_rs.rs,validation.rs,validation_gen.rs,ring_buffer.rs,acpi_shim.c,acpi_shim.h}`, `kernel/uwcc-rs/{Kbuild,Makefile,dkms.conf}` |
| Simulation Stand & E6 Registry (9 crates in `tools/Cargo.toml`) | `tools/{ucc-sim-runtime,ucc-sim-verify,ucc-cleanroom-sim,ucc-safety-contract,ucc-spec-gen,ucc-e6-registry,ucc-stand-ui,ucc-sim-cal,ucc-sim-periph}/` (aux: `tools/driver-in-vm/`) |
| Transitional C++20 Qt6 GUI & D-Bus client | `ucc-gui/src/`, `libucc-dbus/` |
| Packaging / versions / CI / xtask | `crates/xtask/src/{main,maintenance}.rs`, `PKGBUILD`, `CMakeLists.txt`, `debian/`, `ucc.spec`, `package.nix`, `.github/workflows/` |
| `hardening/v1.0-ga` audit logs | `docs/hardening/v1.0-agent{1,2,3,4}.md` |
| Locked v1.1 → v2.0 roadmap (`ADR-07`–`ADR-18`) | `docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md` |

## 2. Do Not Read / Do Not Edit (saves context tokens)

- **Skip large generated/binary assets:** `Cargo.lock`, `flake.lock`, `icons/`, `target/`, `artifacts/`.
- **Aux / optional adapters (do NOT add core features here):** `ucc-session/`, `ucc-gnome/` (optional external GJS), `uccd/3rdparty/`. In `uccd/`, maintain only `com.uniwill.uccd.{conf,policy,service}`, `uccd.service`, `uccd-sleep.service`, and `uccd.8`.

## 3. Hard Invariants (non-negotiable)

1. **Zero raw host hardware I/O in tests:** never touch host `/sys`, `/proc`, `/dev`; use `SysfsRoot` + mock `PlatformBackend`/`LightingTransport`/`Authorizer`.
2. **D-Bus wire parity:** `137` methods and `7` signals on both `com.uniwill.uccd` and `de.uniwill.uccd` (`impl_uccd_methods!`); enforce `MAX_DBUS_JSON_PAYLOAD_BYTES` (256 KiB).
3. **Polkit boundaries:** identify callers via `system-bus-name` only (never `unix-process` PID). `ManageHardware` is required for TDP, `fan.useControl == false`, charge thresholds/type, cTGP, and manual pump voltage.
4. **Pump code `1` (`V12`) is forbidden:** valid manual codes are `0` (`11V`), `2` (`7V`), `3` (`8V`), `4` (`Off`). Reject `1` everywhere.
5. **Zero D3cold GPU wakeups (`ADR-04`):** load `libnvidia-ml.so.1` via `libloading` only when PCI `power/runtime_status == "active"`.
6. **Zero panics in runtime & safe core:** `ucc-core`, `ucc-contracts`, and `ucc-daemon-core` enforce `#![forbid(unsafe_code)]`; no `unwrap()`, `expect()`, `panic!()`, `todo!()` in production crates; recover poisoned locks with `unwrap_or_else(|e| e.into_inner())`.
7. **Transitional Qt6 GUI boundary (`ADR-01`, `ADR-03`, `ADR-14`):** `ucc-gui` links only `Qt6::{Core,Gui,Widgets,DBus,Charts}` + static `libucc-dbus` (never add `KF6`, `Plasma`, `QML`, or `Qt6Bluetooth`); Qt6 is scheduled for full removal per `ADR-14` in `v2.0.0 GA`.
8. **Root file safety, clean licensing & zero sim overhead:** use `libc::O_NOFOLLOW` (under `#[cfg(unix)]`), never hardcode `0o400000`; never import proprietary/OEM modules (`proprietary/`, `uwccd/lighting/oem/`); keep simulation-stand dependencies isolated in `tools/Cargo.toml` with zero overhead in production binaries.

## 4. Exact Commands (prefer targeted runs first to save output tokens)

```bash
export PATH="$HOME/.cargo/bin:$PATH"

# Fast targeted iteration (use during development):
cargo test -q -p <crate> <test_name> --locked --offline

# Mandatory Rust pre-commit gates (`v1.2.0-rc.2` baseline: 2 281 workspace release / 414 sim-mode-a / 24 uwcc-rs no_std):
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
dbus-run-session -- cargo test -q --workspace --release --locked --offline --no-fail-fast
cargo test -q --manifest-path tools/Cargo.toml --workspace --profile sim-mode-a --locked --offline
cargo run -q -p xtask --locked --offline -- check-versions
```

- **Version bumps:** exclusively via `cargo run -p xtask --locked --offline -- release <X.Y.Z> [--dry-run]` (syncs all 10 manifests).
- **Root commands:** use `pkexec` in agent tool calls; write `sudo` in user-facing docs.
- **Commits:** Conventional Commits (`<type>(<scope>): <summary>`). Never run `git push` or `git reset --hard` without explicit user approval.
- **Docs style:** strict engineering prose only; zero marketing fluff or first-person "наш"/"our".

## 5. Progressive Disclosure (read ONLY when your task enters that area)

- Daemon / transactions / D-Bus / Polkit: `crates/uccd/AGENTS.md`, `docs/DBUS_API.md`
- Hardware / sysfs / NVML / BLE / ioctl: `crates/ucc-hardware/AGENTS.md`, `docs/HARDWARE_MATRIX.md`
- Kernel driver (`kernel/uwcc-rs`): `docs/UWCC_DRIVER.md`
- C++20 Qt6 GUI & `interop_daemon` CTest: `ucc-gui/AGENTS.md`
- Deep onboarding & adding D-Bus methods: `docs/AI_AGENT_GUIDE.md`, `docs/ARCHITECTURE.md`
- `hardening/v1.0-ga` audit logs: `docs/hardening/v1.0-agent{1,2,3,4}.md`
- Locked v1.1 → v2.0 Master Plan & Simulation Stand (`ADR-07`–`ADR-18`): `docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`
- Architectural decisions: `docs/rust/execution/decisions/ADR-01..ADR-06`, `ADR-15a`, `ADR-15b`, `ADR-16`
