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

### v1.3.0-rc.1 File-Size Compliance (All Splits Completed)

- **Production & Test Rust (`src/**/*.rs`):** **100% compliant** (`82` `.rs` files, `20,556` LOC total). `src/tests/` is split into 12 files; largest `.rs` file is `src/tests/layout.rs` (`485` LOC).
- **Slint files (`ui/**/*.slint`):** **100% compliant** (`9,571` LOC total, 0 files > `500` LOC). Largest files are `ui/shell.slint` (`458` LOC), `ui/charts/curve_editor.slint` (`449` LOC), and `ui/pages/overview.slint` (`445` LOC).
- **Renderer default:** `crates/ucc-ui/Cargo.toml` intentionally enables `default = ["gpu-femtovg"]` (`i-slint-backend-winit/renderer-femtovg`) with automatic software/CPU fallback and dGPU battery protection (`21a08b4d`).

## 2. Typed DTO / ViewModel Roadmap

Currently `crates/ucc-ui/src/ipc/protocol.rs` exchanges untyped payloads:

- `pub type Data = BTreeMap<&'static str, serde_json::Value>;`
- `pub type Reply = Result<serde_json::Value, String>;`
- Raw JSON strings passed through `Call::Text` / `Call::Profile { json: String }` / `Call::SaveFan` / `Call::SaveKeys`.

**Migration phases (v1.3 → v2.0):**

1. **Phase A — Shared versioned DTOs (`ucc-core` / `ucc-contracts`):**
   - Introduce `GetStateSnapshotResponseDto` and versioned request/response structs with `schema_version` for telemetry, profiles, cooling, dGPU, and system info.
   - Mark cross-process wire enums (`SystemEvent`, `ActionOutcome`, `CapabilityAvailability`, `LeaseResource`) with `#[non_exhaustive]` and `#[serde(other)]` where appropriate so older GUIs tolerate newer daemons cleanly.
   - **[Implemented]** Monotonic `event_seq: u64` (`crates/ucc-core/src/schema_v2/dto.rs:102`) and `ResyncRequired` (`crates/ucc-contracts/src/dto.rs:125`) are implemented; `ipc/protocol.rs:7-8` still uses untyped `Data`/`Reply` pending Phase B migration.
2. **Phase B — Typed `ipc::Client` trait in `ucc-ui`:**
   - Replace `Call::Read(&'static str)` string keys with typed enum variants returning concrete DTOs (`Result<StateSnapshotDto, IpcError>`, `Result<SystemInfoDto, IpcError>`, etc.).
   - Retain a thin backward-compatibility adapter only while talking to older `v1.2.x` daemons lacking newly added optional fields (`powerAdapter`, `enforcedPowerLimit`, `dynamicBoostW`).
3. **Phase C — Pure typed ViewModels:**
   - Remove `serde_json::Value` from `model/` and `view/`. Every UI field maps directly from a typed DTO or domain value with explicit `Option<T>` semantics (for example, `dynamicBoostW: Some(0)` is distinct from `None`).

## 3. Host Telemetry Reads Moved from `ucc-ui` to `uccd` (Completed)

Both legacy Linux direct filesystem reads previously inside `crates/ucc-ui/src/ipc/linux.rs` have been removed:

1. **`/proc/stat` CPU load calculation:** removed from `ipc/linux.rs`. `ipc/telemetry.rs` now parses `GetCpuLoadL2JSON()` returned by `uccd` (`parse_proc_stat` remains `#[cfg(test)]`-only).
2. **`/sys/devices/system/cpu` L2 cache enrichment:** `enrich_topology_l2_json` is removed from `ipc/linux.rs` and served by `uccd`.

Result: `ipc/linux.rs` (D-Bus) and `ipc/windows.rs` (Named Pipe) share the same thin IPC contract without direct `/proc`/`/sys` reads in production `ucc-ui`.

## 4. Extensible `PageRegistry` / `SlotModel` Contract (`V2.GUI.PLUGIN`, M17)

To support M17 extensions (isolated out-of-process `ucc-extension-host` with permissions and quarantine) without coupling core pages to plugin code (**core DTOs implemented** in `crates/ucc-ui/src/view/registry.rs:2,36`):

- **`PageRegistry` *(implemented)*:** ordered registry mapping a stable `PageId` (`&'static str` for built-in routes, namespaced `ext.<plugin_id>.<page>` for extensions) to route metadata: localized title key, icon ID, required capability bitset, and `ExtensionTrustState` (`BuiltIn`, `Verified`, `Quarantined`).
- **`SlotModel` *(implemented)*:** declarative UI extension points hosted inside built-in pages (for example, `overview.cards`, `cooling.aux_panel`, `settings.diagnostics`, `sidebar.plugins`). Each slot renders a bounded, schema-validated card descriptor (`SlotItem`: title, summary value, badge/status, action callback ID) rather than executing arbitrary UI code inside `ucc-ui`.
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
