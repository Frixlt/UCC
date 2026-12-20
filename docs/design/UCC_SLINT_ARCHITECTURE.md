# Rust/Slint GUI Architecture (`crates/ucc-ui`, v1.3 → v2.0)

Target architecture specification for the self-contained Rust/Slint desktop client (`crates/ucc-ui`, `crates/ucc-i18n`), implementing `ADR-14` while preserving workspace isolation (`PROD_LOCK_NO_SIM_OR_UI_DEPS`) and cross-platform parity between Linux (`zbus` D-Bus) and Windows (Named Pipe IPC).

## 1. Module Boundaries & File-Size Budget

Every non-generated Rust and Slint source file in `crates/ucc-ui` must stay **`<= 500` LOC** (`docs/CODING_STANDARD.md`). Dependencies flow strictly downward—`view` and `ui/` never talk to OS transports directly, and `model` never depends on Slint handles.

```
ui/*.slint (declarative presentation, bindings, callbacks only)
   │
   ▼
desktop/   (event loop, window lifecycle, Wayland/X11/DWM glue, timers, tray wake)
   │
   ├──▶ actions/   (user intent → validation → command dispatch, undo draft state)
   ├──▶ view/      (pure ViewModel projection: Model + i18n → Slint properties)
   │       ├──▶ keyboard/  (keyboard layout geometry, zone hit-testing, previews)
   │       └──▶ effects/   (RGB/lightbar effect math & animation frames)
   ├──▶ model/     (pure domain state, telemetry buffers, curve math, draft edits)
   └──▶ ipc/       (Client trait, Linux D-Bus, Windows Named Pipe, transport worker)

render/    (#[cfg(any(test, feature = "render-png"))]: Mock client, PNG export, bench)
```

| Module | Responsibility | Allowed Dependencies | Forbidden |
|---|---|---|---|
| `ipc/` | Transport abstraction (`Client` trait), D-Bus (`linux.rs`), Named Pipe (`windows.rs`), request serialization (`protocol.rs`), telemetry decoding | `ucc-core`, `ucc-contracts`, `ucc-dbus`, `zbus` (Linux), `windows` (Win32) | Slint UI types, layout math, direct `/proc` or `/sys` reads (target v1.4+) |
| `actions/` | Maps UI action tokens to `ipc::Call` commands, enforces confirmation gates (MUX switch), manages uncommitted drafts | `model`, `ipc::protocol`, `ucc-core`, `ucc-dbus` validators | Raw `zbus` calls, blocking the UI thread |
| `model/` | Pure application state, profile drafts, fan/pump curves, telemetry history ring buffers | `ucc-core`, `ucc-contracts`, `serde` | Slint handles, OS I/O, `Instant::now()` / `SystemTime::now()` |
| `view/` | Projects `model` + `ucc-i18n` locale strings into Slint models/properties for each route (`overview`, `profiles`, `cooling`, `dgpu`, `power`, `peripherals`, `settings`, `utility`, `lab`) | `model`, `ucc-i18n`, `keyboard`, `effects`, `ucc_ui` generated bindings | IPC calls, filesystem reads |
| `desktop/` | Window initialization, renderer selection (`gpu-femtovg` / software fallback), power-source signal wakeups, `dwm.rs` (Windows) | `actions`, `view`, `ipc`, `slint`, `ucc-desktop` (Linux) | Domain validation logic duplicated from `ucc-core` |
| `keyboard/` | Physical keyboard layout geometry, per-key/zone selection, mapping overlays | `model`, `ucc-core` | IPC or OS I/O |
| `effects/` | Time-parameterized RGB/lightbar preview rendering | `model` (injected tick/clock) | Raw wall-clock calls, IPC |
| `render/` | Headless mock transport, PNG snapshot export (`--render`), frame benchmark (`--bench`) | Feature-gated `#[cfg(any(test, feature = "render-png"))]` | Shipping in default release binary behavior |
| `ui/` | Declarative Slint components (`shell.slint`, `theme.slint`, `widgets.slint`, `charts.slint`, `pages/*.slint`) | Theme tokens and callback signatures only | Business rules or hardcoded unlocalized copy |

### v1.3 Baseline Audit (`> 500` LOC Items to Split)

- **Production Rust (`src/**/*.rs`):** already compliant. Largest files are `src/render/checks.rs` (475 LOC), `src/view/overview.rs` (468 LOC), and `src/actions/profiles.rs` (455 LOC).
- **Tests (split required):** `src/tests.rs` (2,167 LOC) → split into `src/tests/{navigation,profiles,cooling,telemetry,i18n,layout}.rs`, each `<= 500` LOC.
- **Slint files (split required):**
  - `ui/shell.slint` (1,807 LOC) → extract sidebar, topbar, command-palette/search, toast/dialog overlays, and status bar.
  - `ui/pages/profiles.slint` (962 LOC) → extract profile comparison panel, power-budget editor, and auto-activation matrix.
  - `ui/pages/overview.slint` (943 LOC) → extract layout editor, sensor card grid, and pinned-profiles block.
  - `ui/charts.slint` (846 LOC) → split fan-curve editor from telemetry time-series chart components.
  - `ui/pages/utility.slint` (645 LOC) → extract diagnostics/Doctor view from settings/renderer panel.
  - `ui/pages/peripherals.slint` (637 LOC) → split keyboard preview/palette editor from lightbar/water-cooler panels.

## 2. Typed DTO / ViewModel Roadmap

Currently `crates/ucc-ui/src/ipc/protocol.rs` exchanges untyped payloads:

- `pub type Data = BTreeMap<&'static str, serde_json::Value>;`
- `pub type Reply = Result<serde_json::Value, String>;`
- Raw JSON strings passed through `Call::Text` / `Call::Profile { json: String }` / `Call::SaveFan` / `Call::SaveKeys`.

**Migration phases (v1.3 → v2.0):**

1. **Phase A — Shared versioned DTOs (`ucc-core` / `ucc-contracts`):**
   - Introduce `GetStateSnapshotResponseDto` and versioned request/response structs with `schema_version` for telemetry, profiles, cooling, dGPU, and system info.
   - Mark cross-process wire enums (`SystemEvent`, `ActionOutcome`, `CapabilityAvailability`, `LeaseResource`) with `#[non_exhaustive]` and `#[serde(other)]` where appropriate so older GUIs tolerate newer daemons cleanly.
   - Add monotonic `event_seq` on `EventBus` to support `C06` `ResyncRequired` recovery without losing state transitions.
2. **Phase B — Typed `ipc::Client` trait in `ucc-ui`:**
   - Replace `Call::Read(&'static str)` string keys with typed enum variants returning concrete DTOs (`Result<StateSnapshotDto, IpcError>`, `Result<SystemInfoDto, IpcError>`, etc.).
   - Retain a thin backward-compatibility adapter only while talking to older `v1.2.x` daemons lacking newly added optional fields (`powerAdapter`, `enforcedPowerLimit`, `dynamicBoostW`).
3. **Phase C — Pure typed ViewModels:**
   - Remove `serde_json::Value` from `model/` and `view/`. Every UI field maps directly from a typed DTO or domain value with explicit `Option<T>` semantics (for example, `dynamicBoostW: Some(0)` is distinct from `None`).

## 3. Moving Host Telemetry Reads from `ucc-ui` to `uccd` (Windows L6 Symmetry)

Two Linux-specific direct filesystem reads currently exist inside `crates/ucc-ui/src/ipc/linux.rs`:

1. **`/proc/stat` CPU load calculation** (`ipc/linux.rs:144`): reads `/proc/stat` in-process during `Call::Session` to compute `cpuLoad`.
2. **`/sys/devices/system/cpu` L2 cache enrichment** (`ipc/linux.rs:197`): calls `enrich_topology_l2_json` directly against host sysfs after `GetCpuTopologyJSON`.

**Target v1.4+ design:**

- Move both reads behind `ucc-hardware` (`SysfsRoot`-backed and unit-testable with zero host I/O) and expose them inside `uccd` (`GetMonitorDataSince` / `GetStateSnapshot` for CPU load, and `GetCpuTopologyJSON` / `CpuTopologyDto` for L2 cache metadata).
- Delete `crates/ucc-ui/src/ipc/telemetry.rs` direct-read enrichment paths once `uccd` provides the fields natively.
- Result: `ipc/linux.rs` (D-Bus) and `ipc/windows.rs` (Named Pipe) implement the exact same thin IPC contract (Windows L6 symmetry), and `ucc-ui` performs zero privileged or OS-specific `/proc`/`/sys` reads.

## 4. Extensible `PageRegistry` / `SlotModel` Contract (`V2.GUI.PLUGIN`, M17)

To support M17 extensions (isolated out-of-process `ucc-extension-host` with permissions and quarantine) without coupling core pages to plugin code:

- **`PageRegistry`:** ordered registry mapping a stable `PageId` (`&'static str` for built-in routes, namespaced `ext.<plugin_id>.<page>` for extensions) to route metadata: localized title key, icon ID, required capability bitset, and `ExtensionTrustState` (`BuiltIn`, `Verified`, `Quarantined`).
- **`SlotModel`:** declarative UI extension points hosted inside built-in pages (for example, `overview.cards`, `cooling.aux_panel`, `settings.diagnostics`, `sidebar.plugins`). Each slot renders a bounded, schema-validated card descriptor (`SlotItem`: title, summary value, badge/status, action callback ID) rather than executing arbitrary UI code inside `ucc-ui`.
- **Failure isolation & permissions:**
  - Extension items run in `ucc-extension-host`, never inside the `ucc-ui` process.
  - Missing capabilities or quarantined plugins automatically degrade to a read-only status badge or hide the slot without crashing the shell.
  - Mutations triggered from extension slots pass through the exact same `uccd` Polkit/arbiter authorization path as built-in actions.

## 5. `softbuffer 0.4.8` Patch Retirement Criteria

`crates/ucc-ui/Cargo.toml` patches `crates.io`'s `softbuffer` with `third_party/softbuffer` (`softbuffer 0.4.8`, MIT OR Apache-2.0). Per `third_party/softbuffer/UCC.md`, the patch modifies only the two `wl_shm` allocation sites in `src/backends/wayland/buffer.rs` to allocate `Argb8888`, preserving the premultiplied alpha produced by Slint's CPU software backend.

**All four criteria must pass before retiring the patch:**

1. **Upstream capability:** an upstream `softbuffer` release provides an explicit API for selecting `Argb8888` / premultiplied alpha on Wayland `wl_shm` buffers (or Slint's `i-slint-backend-winit` adopts it directly).
2. **Patch removal:** remove `[patch.crates-io]` from `crates/ucc-ui/Cargo.toml` and delete `third_party/softbuffer/` in a single commit.
3. **Visual regression check:** run `render-png` and live Wayland compositor checks at `1200×780` and `860×600` (RU and EN) verifying rounded corners, shadows, and translucent overlays render without black halos or alpha inversion.
4. **D3cold & memory parity:** confirm software rendering remains default-safe with zero dGPU wakeups when PCI `power/runtime_status == "d3cold"`.
