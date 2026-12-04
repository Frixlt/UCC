# Phase 2 (`v1.1.3` — SSOT & Behavioral Digital Twin): Протокол координации 4 главных агентов

- **Интеграционная ветка:** `phase2/v1.1.3` (ответвлена от `release/v1.1.0` @ `458959e`)
- **Нормативная база:**
  - `docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md` (§2.6, §4 `Phase 2`, §5.1 п.3–4)
  - `docs/architecture/ARCHITECTURE_CONTRACTS.md` (`C03`, `C07`, `C08`, `C09`, `C11`)
  - `docs/architecture/FINAL_ROADMAP.md` (`G-ORACLE`, `G-PLANT`, `G-E6`, `G-SIM`, `G-NUM`)
  - `docs/rust/execution/decisions/ADR-15a-clock-boot-id-and-execution-ports.md`
  - `docs/rust/execution/decisions/ADR-15b-sim-runtime-numerics-and-world-snapshot.md`
  - `docs/rust/execution/decisions/ADR-16-kernel-deadman-switch-and-os-isolation.md`

---

## 1. Правила Git и взаимодействия между 4 агентами

1. **Общая ветка:** все 4 агента работают поверх `origin/phase2/v1.1.3`.
   - Рекомендуемый цикл: работать локально в `phase2/v1.1.3` (или в личной подветке `phase2/agent-<N>` с последующим fast-forward/rebase в `phase2/v1.1.3`).
   - **Перед каждым `git push`:** обязательно выполнить `git fetch origin && git pull --rebase origin phase2/v1.1.3`, прогнать все проверки своей зоны и только потом `git push origin phase2/v1.1.3`.
   - **Никогда не трогать `main` и `release/v1.1.0`** и не делать `git push --force` в `phase2/v1.1.3`.
2. **Жёсткое владение файлами (0 пересечений):** каждый агент редактирует **ТОЛЬКО** свои директории/файлы из таблицы ниже.
   - Единственные общие файлы: `tools/Cargo.toml` (добавление новых workspace members — делается минимальным патчем + `git pull --rebase`), `tools/Cargo.lock` (обновляется Cargo автоматически при сборке `tools/`) и раздел **§4 Статус-борд и Handoff** в этом файле.
3. **Запрет на изменение корневого `Cargo.lock`:** `git diff Cargo.lock` **ОБЯЗАН** оставаться пустым (все sim/spec/oracle зависимости живут исключительно в `tools/Cargo.toml`).
4. **Обязательные инварианты кода:**
   - `#![forbid(unsafe_code)]` во всех новых крейтах под `tools/`.
   - **0 `HashMap` / `HashSet`** в `tools/` (только `BTreeMap` / `BTreeSet`, проверяется `tools/clippy.toml` `clippy::disallowed_types`).
   - Сборка и тесты `tools/`: `cargo clippy --manifest-path tools/Cargo.toml --profile sim-mode-a --workspace --all-targets -- -D warnings` и `cargo test --manifest-path tools/Cargo.toml --profile sim-mode-a --workspace`.
   - **Offline-first:** не тянуть внешние крейты, отсутствующие в локальном кеше Cargo (использовать `std`, workspace-крейты `serde`/`serde_json`/`thiserror`/`ucc-core` и pure-Rust реализации).
   - **Leak-Guard (`C07`):** никаких OEM-дампов (`.rom`, `.bin`, `.aml`, `.dsl`, `.dat`), никаких `DefinitionBlock`/`DSDT`/`SSDT`, никаких бинарников в `tools/cleanroom-stubs/`. Проверяется `python3 scripts/check_arch_docs.py` и `python3 -m unittest tests/test_arch_docs.py`.
   - **Критерий приёмки каждого агента:** `0 P0, 0 P1, 0 P2` после собственного ревью + зелёные тесты и `clippy -D warnings`.

---

## 2. Матрица владения 4 главных агентов

| Агент | Роль | Строго принадлежащие файлы / директории | Контрактные интерфейсы (что отдаёт другим агентам) |
| :---: | :--- | :--- | :--- |
| **Agent 1** | **SSOT `HardwareSpec` + `ucc-spec-gen`** | `specs/hardware/**`, `tools/ucc-spec-gen/**`, `kernel/uwcc-rs/src/validation_gen.rs` | Формальная спецификация `specs/hardware/uniwill/n133mro62.toml` (регистры, RMW-маски, лимиты, `PWBT`/`PWDB`/`PWUP`), генератор `ucc-spec-gen` (генерирует `validation_gen.rs` + `docs/hardware/N133MRO62_GEN.md`), функция `check_zero_diff()` для Agent 4 (`xtask`). |
| **Agent 2** | **Independent Safety Contract & 4-Way Oracle (`C11`, `G-ORACLE`)** | `tools/ucc-safety-contract/**` | Полностью изолированный крейт (**0 зависимостей** от `ucc-hardware`, `uwcc-rs`, `HardwareSpec`, `ucc-spec-gen`!). Обязательные типы: `SafetySource::{PhysicalLimit, HilMeasurement, BoardviewPinout, PublicSpec}` (без `FirmwareDisassembly`), `SafetyInvariant` (с непустым `citation`), `FourWayOracle`, 5-исходный `Verdict::{Pass, Violation, Inconclusive, InfrastructureError, Unsupported}`, null-execution negative control и прогон seeded regressions. |
| **Agent 3** | **Tier 0/1 EC Behavioral Twin & Full `Inou0000AcpiBridge` (`P3`)** | `tools/ucc-cleanroom-sim/**`, `tools/cleanroom-stubs/**` | Полный поведенческий цифровой двойник EC: `Tier0EcModel` (функциональная модель режимов/вентиляторов/TDP/зарядки), `Tier1EcModel` (регистровая модель XRAM `0x0400..=0x0FFF`, RMW-маски, autonomous thermal override, `0x07C5 BIT(4)` watchdog) и расширенный `Inou0000AcpiBridge` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `_Qxx`, WMI `ABBC0F6F`/`ABBC0F72` event queue). |
| **Agent 4** | **`Adversarial Plant Envelope` & Phase 2 CI Gates** | `tools/ucc-sim-runtime/src/plant.rs`, `tools/ucc-sim-runtime/src/lib.rs`, `tools/ucc-sim-runtime/src/runtime.rs`, `crates/xtask/src/arch_check.rs`, `crates/xtask/src/main.rs` | Параметрическая тепловая модель `AdversarialPlantEnvelope` (CPU/GPU тепловые узлы, кривая охлаждения, `thermal_margin` для `T_deadman + latency_to_safe + uncertainty < thermal_margin`, детерминированный `BackwardEuler`, интеграция в `SimRuntime`) + CI-команда `xtask`: `phase2-check` (zero-diff `validation_gen.rs` + сверка `validation.rs` с `IndependentSafetyContract`) и проверка непустых `source`/`citation` и 0 запрещённых зависимостей в `tools/ucc-safety-contract/Cargo.toml`. |

---

## 3. Порядок интеграции и точки стыковки

1. **Параллельный старт (Turn 1):** все 4 агента стартуют одновременно — ни один агент не заблокирован на старте:
   - **Agent 1** создаёт `specs/hardware/uniwill/n133mro62.toml` + `tools/ucc-spec-gen` + `kernel/uwcc-rs/src/validation_gen.rs`.
   - **Agent 2** создаёт `tools/ucc-safety-contract` (строго независимый от `HardwareSpec` по `B6` / `C11`!).
   - **Agent 3** расширяет `tools/ucc-cleanroom-sim` до Tier 0/1 EC + полного `Inou0000AcpiBridge`.
   - **Agent 4** реализует `AdversarialPlantEnvelope` в `tools/ucc-sim-runtime/src/plant.rs` и готовит `xtask` гейты (`phase2-check`).
2. **Синхронизация (после пуша Agent 1 и Agent 2):**
   - **Agent 4** делает `git pull --rebase origin phase2/v1.1.3`, подключает в `xtask` финальную проверку:
     1. `validation_gen.rs` zero-diff с `ucc-spec-gen`;
     2. `tools/ucc-safety-contract/Cargo.toml` имеет **0** зависимостей от `ucc-hardware`, `uwcc-rs`, `ucc-spec-gen`;
     3. каждый инвариант в `ucc-safety-contract` имеет валидный `SafetySource` (без `FirmwareDisassembly`) и непустой `citation`;
     4. сверка границ `kernel/uwcc-rs/src/validation.rs` с `IndependentSafetyContract` (CI блокирует любое расхождение).
   - **Agent 4** также прогоняет сквозной интеграционный сценарий `SimRuntime + AdversarialPlantEnvelope + FourWayOracle` (подтверждает ≥ 1 seeded thermal/fan safety violation и 0 нарушений на чистом сценарии).

---

## 4. Статус-борд и Handoff (обновляется агентами при каждом пуше)

| Агент | Статус | Последний коммит | Экспортируемые артефакты / заметки для других агентов |
| :---: | :---: | :---: | :--- |
| **Agent 1** | `DONE (Round 3 hardened)` | `1bc0ca4` | `specs/hardware/uniwill/n133mro62.toml` (25 forbidden ranges, tightened RMW `forbidden_bits`), `tools/ucc-spec-gen` (bounded non-symlink loader, `OsString` CLI, atomic writes, HTML/BiDi-safe codegen, 23/23 tests), `kernel/uwcc-rs/src/validation_gen.rs`, `docs/hardware/N133MRO62_GEN.md`, Gate 1-4 bypass hardening + `validation_gen.rs` Gate 4 coverage |
| **Agent 2** | `DONE` | `f93f78e` | `tools/ucc-safety-contract` (0 deps on `ucc-hardware`/`uwcc-rs`/`ucc-spec-gen`/`HardwareSpec`, 28/28 tests, 3×10-reviewer audits closed to 0 P0/P1/P2, `xtask phase2-check` PASS). Public API for Agent 4: `SafetySource`, `SafetyDomain`, `InvariantId`, `SafetyInvariant`, `SafetyLimits`, `IndependentSafetyContract` (`check_kernel_deadman_bounds`, `check_pump_step_bound`), `DEFAULT_SAFETY_CATALOG`, `validate_catalog`, `CatalogValidationError`, `INV_HW_*`/`INV_CTRL_*`/`INV_TIME_*`/`INV_TRACE_*` (13 constants), `FourWayOracle`, `Verdict`, `InvariantOutcome`, `OracleReport`, `aggregate_verdicts`, `OracleTrace`, `PlantSample`, `ObservedPumpVoltage`, `ContractWriteState`, `ContractTxOutcome`, `TxAuditRecord`, `OwnershipEvent`, `DeadmanBudget`, `DeadmanState`, `DeadmanObservation`, `BootLeaseObservation`, `TraceGap`, `TraceGapKind`, `TraceMetadata`. |
| **Agent 3** | `DONE (Wave 3 hardened)` | `310b964` | `Tier0EcModel`, `Tier1EcModel` (100% `n133mro62.toml` `0x0400..=0x0FFF` SSOT parity, bidirectional latched/unlatched `0x0F5D..=0x0F5F` factory reload, live RamFan hysteresis/all-zero validation, readback mirrors `0x075B/0x075C/0x0788/0x07D5/0x0463`, deferred `load_ramfan_table` Tier0 parity, `fan_duty_raw_to_pct`/`fan_duty_pct_to_raw`), `EcBridgeBackend` + live `Inou0000AcpiBridge::with_tier1_ec` (bounded actuator & WMI queues, atomic `step_thermal`, `inou0000_stub.asl` < 6 KiB), `fw_manifest` single-open multi-hop P1-11 & `it5571` cast-free — 33/33 crate tests (135/135 tools) + clippy `-D warnings` + strict `--all-targets` casts + leak-guard OK |
| **Agent 4** | `DONE` | `fdd281b` | `tools/ucc-sim-runtime/src/plant.rs` (`AdversarialPlantEnvelope`, 2-node CPU+dGPU+heatsink RC, 5 adversarial profiles, multi-rate `TimestampedActuatorEvent`, `evaluate_thermal_margin` C03, bit-exact `WorldSnapshot` restore), E2E `SimRuntime + AdversarialPlantEnvelope + FourWayOracle` test (`tools/ucc-sim-runtime/src/lib.rs`, 129/129 tools tests), `cargo xtask phase2-check` (4 fail-closed CI gates, 72/72 xtask tests; 4/4 gates green against Agent 1 + Agent 2). |
