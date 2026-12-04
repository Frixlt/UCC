# Phase 3 (`v1.2.0` — M15.9, M16 Contract-First Core & Full Simulation Stand): Протокол координации 4 главных агентов

- **Интеграционная ветка:** `phase3/v1.2.0` (ответвлена от `origin/main` @ `b5b88ce`, релиз `v1.1.3`)
- **Целевой релиз:** `v1.2.0 GA` (закрытие 47 обязательных требований `release = "1.2.0"` в `docs/architecture/REQUIREMENTS_TRACEABILITY.toml`)
- **Нормативная база:**
  - `docs/architecture/FINAL_ROADMAP.md` (Этапы 2–4: `G-PROCESS`, `G-FENCE`, `G-JOURNAL`, `G-NUM`, `G-SIM`, `G-PLANT`, `G-ORACLE`, `G-E6`, `G-INPUT`, `G-GUI`, `G-RELEASE`)
  - `docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md` (`M15.9`, `M16.0–M16.6`, §6.4–§6.5)
  - `docs/architecture/ARCHITECTURE_CONTRACTS.md` (`C01–C13`)
  - `docs/architecture/REQUIREMENTS_TRACEABILITY.toml` (`M16.*`, `STAND.*`)

## 1. Правила Git и взаимодействия между 4 агентами

1. **Общая интеграционная ветка:** все 4 агента работают поверх `origin/phase3/v1.2.0`.
   - Допускается работа в личной подветке `phase3/agent-<N>` с последующим `git pull --rebase origin phase3/v1.2.0` и fast-forward пушем в `phase3/v1.2.0`.
   - **Перед каждым `git push`:** обязательно выполнить `git fetch origin && git pull --rebase origin phase3/v1.2.0`, прогнать проверки своей зоны и только затем пушить в `phase3/v1.2.0`.
   - **Никогда не пушить напрямую в `main`** и не делать `git push --force` в `phase3/v1.2.0`.
2. **Жёсткое владение файлами (0 пересечений):** каждый агент редактирует **ТОЛЬКО** свои директории/файлы из таблицы §2.
   - Единственные общие файлы: корневой `Cargo.toml` (подключение `ucc-contracts` и `ucc-daemon-core` — только Agent 1), `tools/Cargo.toml` (подключение новых крейтов симулятора — минимальный патч + rebase), соответствующие `Cargo.lock` / `tools/Cargo.lock` и раздел **§4 Статус-борд и Handoff** в этом документе.
3. **Изоляция графа зависимостей (`STAND.GRAPH`, `C08`):**
   - Ни одна sim-only зависимость (`tools/*`, `proptest`, `stateright`, `ratatui`, TUI/GUI-крейты стенда) **не имеет права** попасть в корневой `Cargo.lock` (`xtask arch-check` блокирует CI).
   - `tools/ucc-safety-contract` сохраняет **0** зависимостей от `ucc-hardware`, `uwcc-rs`, `ucc-spec-gen` и `HardwareSpec` (`xtask phase2-check`).
4. **Обязательные инварианты кода:**
   - `#![forbid(unsafe_code)]` и **0 `HashMap`/`HashSet`** во всех крейтах `tools/` (только `BTreeMap`/`BTreeSet`).
   - В `crates/ucc-daemon-core`: каждый исходный файл `≤ 800` non-test LOC; 0 синхронных EC-чтений в inline `StateStore` read-путях; `UccdFacade ≤ 12` полей и `0` бизнес-мьютексов.
   - Обратная совместимость: все `130` D-Bus методов и `7` сигналов на обоих Linux-именах сохраняются без ломающих изменений; новые M16-методы (`GetCapabilitiesJSON`, `ExecuteActionJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) строго аддитивные.
   - **Leak-Guard (`C07`):** никаких OEM-дампов (`.rom`, `.bin`, `.aml`, `.dsl`, `.dat`), `DefinitionBlock`/`DSDT`/`SSDT` в репозитории. Проверяется `python3 scripts/check_arch_docs.py --repo-root .` и `python3 tests/test_arch_docs.py`.
   - **Критерий приёмки каждого агента:** `0 P0, 0 P1` после ревью + зелёные `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `xtask arch-check` / `phase2-check` / `phase3-check` и тесты.

## 2. Матрица владения 4 главных агентов

| Агент | Роль и требования `1.2.0` | Строго принадлежащие файлы / директории | Контрактные интерфейсы (что отдаёт другим агентам) |
| :---: | :--- | :--- | :--- |
| **Agent 1** | **M16 Core & Contracts** (`M16.CORE`, `M16.STATE`, `M16.ARBITER`, `M16.TRANS`, `M16.LEASES`) | `crates/ucc-contracts/**`, `crates/ucc-daemon-core/**`, корневой `Cargo.toml` (добавление 2 workspace members) | `ucc-contracts` (`ActionPayload`, `CoreCommand`, `CapabilitySnapshot`, `LeaseRequest`/`SessionIdentity`, `WriteState`/`TxOutcome`, `required_privilege`, DTO 4 новых D-Bus методов); `ucc-daemon-core` (`StateStore` на `ArcSwap`, `LeaseManager`, `HardwareArbiter` P0–P4 + `DomainMask` + `arbiter_epoch`, `LifecycleCoordinator`, `ProfileTxEngine` + durable `TxJournal`, 6 контроллеров `≤ 800` LOC, `ActionExecutor`, `EventBus`). |
| **Agent 2** | `WAVE A+B DONE` | `0b2d2a7` | Волна A+B завершены: M15.9, обратимая миграция `ucc-config` (`v1.0 ↔ v1.2`), `ucc-cli` (`run`, `profile set --for`, `export`/`import`, `reset --safe`), тонкий `UccdFacade` (10 полей, 0 бизнес-мьютексов, `xtask phase3-check` PASS), 130+4 D-Bus/IPC методов + 7 сигналов на обоих Linux-именах, автоотзыв `SessionBound` lease по `NameOwnerChanged` и Named Pipe EOF, golden superset contract tests (558/558 тестов PASS) |
| **Agent 3** | `WAVE A + B DONE` | `bfbcaf2` | Wave A + Wave B complete: post-v1.1.3 backlog closed, `STAND.TRACE` (`SimTrace` + opt-in `<= 256 KiB` `BlackBoxRingBuffer` + `TraceGap`), `tools/ucc-sim-cal` (`STAND.CAL`), `tools/ucc-sim-periph` (`STAND.PERIPH` + `STAND.INPUT` 8000 Hz), and Wave B `m16_integration.rs` wiring live production `ucc-daemon-core` (`ActionExecutor`/`StateStore`/`LeaseManager`/`HardwareArbiter`/`CapabilityRegistry`/`EventBus`) for `STAND.INTEGRATION`, `STAND.DIFF` (baseline vs M16 with `BUG-07` scoped allowlist), and `STAND.MODE-B` (multi-threaded IPC + `revoke_session`). All 154 `tools/` tests + `clippy -D warnings` + `fmt --check` + `check_arch_docs` PASS; root `Cargo.lock` & `crates/` untouched |
| **Agent 4** | **Stand TUI/GUI, Signed E6 Registry & Phase 3 CI/Release Gates** (`STAND.TUI`, `STAND.GUI`, `STAND.TRUSTED-E6`, `STAND.EVIDENCE`, `STAND.GRAPH`, `STAND.TOOLS`, `G-GUI`, `G-RELEASE`) | `tools/ucc-stand-ui/**`, `tools/ucc-e6-registry/**`, `crates/xtask/**`, `.github/workflows/**`, `scripts/check_arch_docs.py`, `tests/test_arch_docs.py` | Интерактивный Rust TUI + графический UI стенда `ucc-stand-ui` (Replay/Seek/Time-Travel/Inspector/Fault controls, Linux + Windows); подписанный E0–E6 реестр `ucc-e6-registry` с ротацией/отзывом ключей и защитой от rollback; `xtask phase3-check` (проверка `UccdFacade ≤ 12` полей, `≤ 800` LOC, `tools/Cargo.toml` в `check-versions`, `src/validation_gen.rs` в `packaging_contracts.rs`, проверка evidence для `--mode release-gate --target-release 1.2.0`). |

## 3. Порядок интеграции и точки стыковки

1. **Волна A — Параллельный старт (Turn 1, 0 взаимных блокировок):**
   - **Agent 1** создаёт `crates/ucc-contracts` и каркас `crates/ucc-daemon-core` (`StateStore`, `LeaseManager`, `HardwareArbiter`, `LifecycleCoordinator`, `ProfileTxEngine` + `TxJournal`).
   - **Agent 2** выполняет весь `M15.9` (Win32 Overlapped Named Pipe + event-driven `wmi`/`pow`/`tel` воркеры), обратимую миграцию `ucc-config` (`v1.0 ↔ v1.2`) и новые команды `ucc-cli`.
   - **Agent 3** реализует `SimTrace` Black-Box `≤ 256 KiB`, `tools/ucc-sim-cal`, `tools/ucc-sim-periph` (виртуальная HID/BLE периферия + 8000 Hz) и закрывает backlog `ucc-sim-runtime`/`ucc-sim-verify`.
   - **Agent 4** реализует `tools/ucc-e6-registry`, `tools/ucc-stand-ui` (TUI + GUI поверх `SimRuntime` / `WorldSnapshot` / `SimTrace`) и расширяет `xtask` (`phase3-check`, `tools/Cargo.toml` в `check-versions`, `validation_gen.rs` в `packaging_contracts`).
2. **Волна B — Стыковка M16 (после пуша `ucc-contracts` + `ucc-daemon-core` от Agent 1):**
   - **Agent 2** переводит `uccd` на тонкий `UccdFacade` (`≤ 12` полей, `0` бизнес-мьютексов), подключает 4 аддитивных D-Bus метода и golden superset contract tests.
   - **Agent 3** подключает боевой `ucc-daemon-core` в `ucc-sim-runtime` (`STAND.INTEGRATION`), прогоняет `STAND.DIFF` (baseline vs M16) и `STAND.MODE-B`.
   - **Agent 4** включает строгий режим `xtask phase3-check` в `.github/workflows/build.yml` и `.github/workflows/release.yml` и проверяет `REQUIREMENTS_TRACEABILITY.toml` под `--target-release 1.2.0`.
3. **Волна C — Финальный аудит и релиз-кандидат `v1.2.0`:**
   - 10-агентный adversarial-аудит объединённой ветки `phase3/v1.2.0`, прогон всех CI-матриц (Linux, Windows MSVC, Nix, CodeQL, `sim-mode-a`, CTest GUI/interop) и подготовка PR `phase3/v1.2.0 → main`.

## 4. Статус-борд и Handoff (обновляется агентами при каждом пуше)

| Агент | Статус | Последний коммит | Экспортируемые артефакты / заметки для других агентов |
| :---: | :---: | :---: | :--- |
| **Agent 1** | `WAVE C DONE (0 P0 / 0 P1 / 0 P2)` | `78701d6` | Полный 8-шаговый цикл Wave C завершён по `ucc-contracts`, `ucc-daemon-core`, `ucc-core`, `ucc-hardware` и `ucc-lighting`: (1) `ucc-contracts` + `ucc-daemon-core` доведены до `0 P0 / 0 P1 / 0 P2` (3 раунда R1–R10 -> `3ec89b6`, `59093aa`), применены 32 измеримые оптимизации O1–O9 (`f6c0445`: single-pass JSON validation/privilege, `ArcSwap::load()`, `[DomainExecutor; 6]` + `Arc<FenceState>` + `TaskSlot<T>`, `min_expiry_awake_ns` + `Arc<str>`, `TxJournal::append_durable_batch` + потоковый `Fnv1a64`, zero-copy `OdmTdpStep`, `O(log N)` FIFO `IdempotencyCache`), закрыты 3 гонки в `arbiter.rs` (`3fb19da`, S6-R3 `0/0/0/0`); (2) Step 7 по `ucc-core`/`ucc-hardware`/`ucc-lighting` доведён до `0 P0 / 0 P1 / 0 P2` (`819ffce`, `78701d6`: serde-валидация V12 `tablePump`/fan curves, charging clear-сентинелы, `selectedKeyboardProfile` precedence, Windows native NVML/NvAPI при сохранении Linux D3cold, полная маска `0x07` на `EC 0x07C6`, bounded `64 KiB` `sysfs::read_string` + Miri provenance, `finite_or_sentinel` в telemetry JSON, `MAX_PHYSICAL_MONITORS`, lock-free `freq_paths_cache` на `Arc<[PathBuf]>`). Все проверки зелёные (`fmt --check`, `clippy --workspace --all-targets -- -D warnings`, `tools/Cargo.toml`, тесты всех 5 крейтов, `xtask arch-check`, `xtask phase3-check`). |
| **Agent 2** | `WAVE A DONE` | `4edbeee` | Волна A завершена: M15.9 (Win32 Overlapped Named Pipe < 100 ms тесты, Linux `poll(2)`+`EventFd` в `uccd-worker-wmi`, event-driven `uccd-worker-pow` + 5 s TTL кэш sysfs, `Condvar`-парковка `uccd-worker-tel`), обратимая миграция `ucc-config` (`v1.0 ↔ v1.2` с downgrade-гардами), `ucc-cli` (`run`, `profile set --for`, `export`/`import`, `reset --safe`). Ожидает `ucc-contracts` + `ucc-daemon-core` от Agent 1 для Волны B |
| **Agent 3** | `WAVE A DONE (ready for Wave B ucc-daemon-core)` | `6f2c1e0` | Closed post-v1.1.3 backlog (`runtime.rs`, `controller.rs`, `ports.rs`, `ucc-sim-verify`), `STAND.TRACE` (versioned `SimTrace` + opt-in `<= 256 KiB` `BlackBoxRingBuffer` + `TraceGap`), new `tools/ucc-sim-cal` (`STAND.CAL` calibration/identifiability/holdout), new `tools/ucc-sim-periph` (`STAND.PERIPH` HID/BLE faults + `STAND.INPUT` bounded 8000 Hz pipeline), plus `STAND.DIFF` (`diff_runner.rs`) & `STAND.MODE-B` (`mode_b.rs`) — 147/147 `tools/` tests + `clippy -D warnings` + `fmt --check` + `check_arch_docs` OK; awaiting Agent 1 `ucc-daemon-core` for `STAND.INTEGRATION` wiring |
| **Agent 4** | `WAVE_B_DONE` | `HEAD` | Созданы `tools/ucc-e6-registry` (E0–E6 signed provenance, key rotation/revocation, anti-rollback), `tools/ucc-stand-ui` (Replay/Seek, Time-Travel branching, Inspector, TUI + CPU-only HTML5/SVG GUI), `cargo xtask phase3-check` (4 гейта), `tools/Cargo.toml` в `check-versions` (9 манифестов) и `src/validation_gen.rs` в `packaging_contracts.rs` |
